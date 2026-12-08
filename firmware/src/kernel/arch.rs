//! Cortex-M4F exception entry and process stacks.

use alloc::vec;
use core::arch::global_asm;
use cortex_m::{asm, interrupt, peripheral::SCB};

pub type Entry = extern "C" fn() -> !;
#[cfg(feature = "phase2-resources")]
pub(super) const STACK_PAINT: u32 = 0xa5e7_3c19;

pub(super) fn stack(entry: Entry, bytes: usize) -> (usize, usize, usize) {
    // Thread stacks stay allocated for the lifetime of this firmware.
    // u64 storage gives the hardware exception frame 8-byte alignment.
    let paint = if cfg!(feature = "phase2-resources") { 0xa5e7_3c19_a5e7_3c19u64 } else { 0 };
    let words = alloc::boxed::Box::leak(vec![paint; bytes.div_ceil(8)].into_boxed_slice());
    let base = words.as_mut_ptr();
    let bottom = base.expose_provenance();
    let top = bottom + words.len() * size_of::<u64>();
    #[cfg(feature = "phase2-resources")]
    {
        let frame_start = words.len() - (SOFTWARE_WORDS + BASIC_WORDS).div_ceil(2);
        words[frame_start..].fill(0);
    }
    let frame = unsafe { initial_frame(top, entry as usize, 0, [0; 3]) };
    (frame, bottom, top)
}

pub(super) const THREAD_PSP: u32 = 0xffff_fffd;
pub(super) const THREAD_PSP_FP: u32 = 0xffff_ffed;
pub(super) const BASIC_WORDS: usize = 8;
pub(super) const SOFTWARE_WORDS: usize = 9;
pub(super) const HIGH_FP_WORDS: usize = 16;
pub(super) const LOW_FP_WORDS: usize = 18;

/// The caller owns a zeroed, aligned stack with space for the initial frame.
pub(super) unsafe fn initial_frame(top: usize, pc: usize, lr: usize, args: [u32; 3]) -> usize {
    // Software restores EXC_RETURN and r4-r11. The CPU restores the remainder.
    let frame = (top as *mut u32).wrapping_sub(SOFTWARE_WORDS + BASIC_WORDS);
    unsafe {
        frame.write(THREAD_PSP);
        for (register, value) in args.into_iter().enumerate() {
            frame.add(SOFTWARE_WORDS + register).write(value);
        }
        frame.add(SOFTWARE_WORDS + 5).write(lr as u32);
        frame.add(SOFTWARE_WORDS + 6).write(pc as u32 & !1);
        frame.add(SOFTWARE_WORDS + 7).write(1 << 24);
    }
    frame.expose_provenance()
}

pub(super) fn request_switch() {
    SCB::set_pendsv();
}

pub(super) fn start() -> ! {
    request_switch();
    // The first PendSV return installs the initial process stack.
    unsafe { interrupt::enable() };
    asm::isb();
    loop {
        asm::wfi();
    }
}

// Rust selects the context only after the previous thread's registers are
// saved. PendSV keeps PRIMASK set until the replacement PSP is installed.
global_asm!(
    ".syntax unified",
    ".thumb",
    ".fpu fpv4-sp-d16",
    ".section .text.PendSV, \"ax\", %progbits",
    ".global PendSV",
    ".type PendSV,%function",
    ".thumb_func",
    "PendSV:",
    "mrs r3, primask",
    "cpsid i",
    "push {{r3, lr}}",
    "movs r0, #0",
    "tst lr, #4",
    "beq 1f",
    "mrs r0, psp",
    "mrs r1, control",
    "tst r1, #1",
    "beq 2f",
    // Validate an unprivileged PSP before any privileged store to that stack.
    "push {{r0, lr}}",
    "mov r1, lr",
    "bl hepha_check_user_save",
    "mov r2, r0",
    "pop {{r0, lr}}",
    "cbnz r2, 2f",
    "movs r0, #0",
    "b 1f",
    "2:",
    "tst lr, #0x10",
    "it eq",
    "vstmdbeq r0!, {{s16-s31}}",
    "stmdb r0!, {{r4-r11}}",
    "str lr, [r0, #-4]!",
    "1:",
    "bl hepha_select_context",
    "ldr lr, [r0], #4",
    "ldmia r0!, {{r4-r11}}",
    "tst lr, #0x10",
    "it eq",
    "vldmiaeq r0!, {{s16-s31}}",
    "msr psp, r0",
    "isb",
    "pop {{r2, r3}}",
    "msr primask, r2",
    "bx lr",
    ".size PendSV, . - PendSV",
);
