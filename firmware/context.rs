//! Single-core Cortex-M4F port for RusT-thread's PendSV interface.

use core::ptr;
use cortex_m::{asm, interrupt, peripheral::SCB};

#[unsafe(no_mangle)]
static mut SWITCH_FROM_THREAD: *mut u32 = ptr::null_mut();
#[unsafe(no_mangle)]
static mut SWITCH_TO_THREAD: *mut u32 = ptr::null_mut();
#[unsafe(no_mangle)]
static mut SWITCH_FLAG: u32 = 0;

pub fn init() {}

pub fn rt_hw_context_switch(from_sp: *mut u32, to_sp: *mut u32) {
    interrupt::free(|_| {
        // The scheduler owns both stack slots. No thread can modify these
        // pointers while interrupts are masked or PendSV is executing.
        unsafe {
            if SWITCH_FLAG == 0 {
                SWITCH_FROM_THREAD = from_sp;
            }
            SWITCH_TO_THREAD = to_sp;
            SWITCH_FLAG = 1;
        }
        SCB::set_pendsv();
    });
}

pub fn rt_hw_context_switch_interrupt(from_sp: *mut u32, to_sp: *mut u32) {
    rt_hw_context_switch(from_sp, to_sp);
}

pub fn rt_hw_context_switch_to(to_sp: *mut u32) -> ! {
    rt_hw_context_switch(ptr::null_mut(), to_sp);
    // This is only called for the initial dispatch. The thread uses PSP.
    unsafe { interrupt::enable() };
    asm::isb();
    loop {
        asm::wfi();
    }
}

// Save EXC_RETURN ahead of r4-r11, matching the initial frame in cpuport.rs.
// The processor saves the low FP registers when an extended frame is active.
core::arch::global_asm!(
    ".syntax unified",
    ".thumb",
    ".section .text.PendSV, \"ax\", %progbits",
    ".global PendSV",
    ".type PendSV,%function",
    ".thumb_func",
    "PendSV:",
    "mrs r2, primask",
    "cpsid i",
    "ldr r0, =SWITCH_FLAG",
    "ldr r1, [r0]",
    "cbz r1, 2f",
    "movs r1, #0",
    "str r1, [r0]",
    "ldr r0, =SWITCH_FROM_THREAD",
    "ldr r0, [r0]",
    "cbz r0, 1f",
    "mrs r1, psp",
    "tst lr, #0x10",
    "it eq",
    "vstmdbeq r1!, {{s16-s31}}",
    "stmdb r1!, {{r4-r11}}",
    "str lr, [r1, #-4]!",
    "str r1, [r0]",
    "1:",
    "ldr r0, =SWITCH_TO_THREAD",
    "ldr r0, [r0]",
    "ldr r0, [r0]",
    "ldr lr, [r0], #4",
    "ldmia r0!, {{r4-r11}}",
    "tst lr, #0x10",
    "it eq",
    "vldmiaeq r0!, {{s16-s31}}",
    "msr psp, r0",
    "isb",
    "2:",
    "msr primask, r2",
    "bx lr",
    ".size PendSV, . - PendSV",
);
