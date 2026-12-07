//! Cortex-M4F exception entry and process stacks.

use alloc::vec;
use core::arch::global_asm;
use cortex_m::{asm, interrupt, peripheral::SCB};

pub type Entry = extern "C" fn() -> !;

pub(super) fn stack(entry: Entry, bytes: usize) -> (usize, usize, usize) {
    // Thread stacks stay allocated for the lifetime of this firmware.
    // u64 storage gives the hardware exception frame 8-byte alignment.
    let words = alloc::boxed::Box::leak(vec![0u64; bytes.div_ceil(8)].into_boxed_slice());
    let base = words.as_mut_ptr();
    let bottom = base.addr();
    let top = bottom + words.len() * size_of::<u64>();

    // PendSV restores EXC_RETURN and r4-r11 first. Exception return then
    // restores r0-r3, r12, lr, pc and xPSR from the hardware frame.
    let frame = unsafe { base.add(words.len()).cast::<u32>().sub(17) };
    unsafe {
        frame.write(0xffff_fffd);
        frame.add(15).write(entry as usize as u32 & !1);
        frame.add(16).write(1 << 24);
    }
    (frame as usize, bottom, top)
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
