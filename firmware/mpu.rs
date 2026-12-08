//! A bounded Cortex-M user-mode inference call and its isolation controls.

use core::{
    arch::global_asm,
    cell::UnsafeCell,
    sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed},
};
use cortex_m::{asm, peripheral::MPU, register::primask};

const STACK_BYTES: usize = 1024;
const SCB_SHCSR: *mut u32 = 0xe000_ed24 as *mut u32;
const SCB_CFSR: *mut u32 = 0xe000_ed28 as *mut u32;
const SCB_MMFAR: *const u32 = 0xe000_ed34 as *const u32;
const MEMMANAGE_ENABLE: u32 = 1 << 16;
const DATA_ACCESS_FAULT: u32 = (1 << 7) | (1 << 1);
const CANARY: u32 = 0x51af_e016;
const SEED: u32 = 3;

#[repr(C, align(1024))]
struct UserStack([u8; STACK_BYTES]);

#[repr(C, align(32))]
struct UserData([u32; 8]);

static mut STACK: UserStack = UserStack([0; STACK_BYTES]);
static mut OUTPUT: UserData = UserData([0; 8]);
// This dedicated canary remains outside the two writable user regions.
static mut PEER: u32 = CANARY;
static ACTIVE: AtomicBool = AtomicBool::new(false);
static STATUS: AtomicU32 = AtomicU32::new(0);
static DENIED: AtomicU32 = AtomicU32::new(0);

// The exception handlers run synchronously during this call. There is no
// unrelated scheduling or borrowing of the process stack while it is active.
unsafe extern "C" {
    fn hepha_user_enter(stack_top: usize, data: *mut u32, peer: *mut u32, seed: u32);
    static hepha_mpu_denied_store: UnsafeCell<u8>;
    static hepha_mpu_after_store: UnsafeCell<u8>;
    static hepha_mpu_after_svc: UnsafeCell<u8>;
}

fn stack_base() -> usize {
    (&raw mut STACK).addr()
}

fn region(mpu: &MPU, index: u32, base: usize, bytes: usize, attributes: u32) {
    assert_eq!(base % bytes, 0);
    let size = bytes.ilog2() - 1;
    unsafe {
        mpu.rnr.write(index);
        mpu.rbar.write(base as u32);
        mpu.rasr.write(attributes | (size << 1) | 1);
    }
}

pub fn verify(mpu: &mut MPU) -> [u32; 4] {
    assert!(primask::read().is_inactive());
    assert!(!ACTIVE.swap(true, Relaxed));
    let data = (&raw mut OUTPUT).cast::<u32>();
    let peer = &raw mut PEER;
    let expected = crate::model::classify(SEED);
    unsafe {
        assert_eq!(mpu.ctrl.read(), 0);
        assert!(((mpu._type.read() >> 8) & 0xff) >= 3);
        assert_eq!(SCB_CFSR.read_volatile() & 0xff, 0);
    }
    const FLASH_RO_EXEC: u32 = (6 << 24) | (1 << 17);
    const SRAM_RW_XN: u32 = (1 << 28) | (3 << 24) | (1 << 17);
    region(mpu, 0, 0x0800_0000, 1024 * 1024, FLASH_RO_EXEC);
    region(mpu, 1, stack_base(), STACK_BYTES, SRAM_RW_XN);
    region(mpu, 2, data.addr(), size_of::<UserData>(), SRAM_RW_XN);
    unsafe {
        let control = SCB_SHCSR.read_volatile();
        SCB_SHCSR.write_volatile(control | MEMMANAGE_ENABLE);
        mpu.ctrl.write(0b101); // privileged background map and MPU enabled
        asm::dsb();
        asm::isb();
        hepha_user_enter(stack_base() + STACK_BYTES, data, peer, SEED);
        mpu.ctrl.write(0);
        SCB_SHCSR.write_volatile(control);
        asm::dsb();
        asm::isb();
        assert_eq!(data.read_volatile(), expected);
        assert_eq!(peer.read_volatile(), CANARY);
    }
    assert_eq!(STATUS.load(Relaxed), DATA_ACCESS_FAULT);
    assert_eq!(DENIED.load(Relaxed), 1);
    assert!(!ACTIVE.load(Relaxed));
    [SEED, expected, STATUS.load(Relaxed), CANARY]
}

#[unsafe(no_mangle)]
extern "C" fn hepha_user_classify(seed: u32) -> u32 {
    crate::model::classify(seed)
}

fn checked_frame(frame: *mut u32) -> &'static mut [u32; 8] {
    let base = stack_base();
    assert!(ACTIVE.load(Relaxed) && frame.addr() % 8 == 0
            && (base..=base + STACK_BYTES - size_of::<[u32; 8]>()).contains(&frame.addr()));
    // Hardware stacked the eight basic registers on the dedicated process stack.
    unsafe { &mut *frame.cast::<[u32; 8]>() }
}

#[unsafe(no_mangle)]
extern "C" fn hepha_mpu_fault(frame: *mut u32) {
    let frame = checked_frame(frame);
    let denied_pc = (&raw const hepha_mpu_denied_store).addr() as u32;
    let resume_pc = (&raw const hepha_mpu_after_store).addr() as u32;
    assert_eq!(frame[6], denied_pc & !1);
    let status = unsafe { SCB_CFSR.read_volatile() } & 0xff;
    assert_eq!(status, DATA_ACCESS_FAULT);
    assert_eq!(unsafe { SCB_MMFAR.read_volatile() }, (&raw mut PEER).addr() as u32);
    assert_eq!(DENIED.fetch_add(1, Relaxed), 0);
    STATUS.store(status, Relaxed);
    unsafe { SCB_CFSR.write_volatile(status) };
    frame[6] = resume_pc & !1;
}

#[unsafe(no_mangle)]
extern "C" fn hepha_mpu_leave(frame: *mut u32) {
    let frame = checked_frame(frame);
    assert_eq!(frame[6], (&raw const hepha_mpu_after_svc).addr() as u32 & !1);
    assert_eq!(DENIED.load(Relaxed), 1);
    ACTIVE.store(false, Relaxed);
    unsafe {
        core::arch::asm!(
            "mrs {scratch}, control",
            "bic {scratch}, {scratch}, #1",
            "msr control, {scratch}",
            "isb",
            scratch = out(reg) _,
            options(nostack),
        );
    }
}

global_asm!(
    ".syntax unified",
    ".thumb",
    ".section .text.hepha_mpu, \"ax\", %progbits",
    ".global hepha_user_enter",
    ".thumb_func",
    "hepha_user_enter:",
    "push {{r4, r5, r6, lr}}",
    "mov r4, r1",
    "mov r5, r2",
    "mrs r6, control",
    "msr psp, r0",
    "orr r1, r6, #3", // use PSP in unprivileged thread mode
    "mov r0, r3",
    "cpsie i",
    "msr control, r1",
    "isb",
    "bl hepha_user_classify",
    "str r0, [r4]",
    ".global hepha_mpu_denied_store",
    "hepha_mpu_denied_store:",
    "str r0, [r5]",
    ".global hepha_mpu_after_store",
    "hepha_mpu_after_store:",
    "svc #0",
    ".global hepha_mpu_after_svc",
    "hepha_mpu_after_svc:",
    "cpsid i",
    "msr control, r6",
    "isb",
    "pop {{r4, r5, r6, pc}}",
    ".global MemoryManagement",
    ".thumb_func",
    "MemoryManagement:",
    "mrs r0, psp",
    "b hepha_mpu_fault",
    ".global SVCall",
    ".thumb_func",
    "SVCall:",
    "mrs r0, psp",
    "b hepha_mpu_leave",
);
