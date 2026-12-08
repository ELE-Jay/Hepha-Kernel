//! The board runs these checks before collecting workload timestamps.

use alloc::boxed::Box;
use core::arch::global_asm;
use core::sync::atomic::{AtomicU32, Ordering::SeqCst};
use hepha_kernel::{self as kernel, Mailbox, NotifyError, Semaphore};

static TIMEOUT: Semaphore = Semaphore::new(0, 1);
static START: Semaphore = Semaphore::new(0, 1);
static STARTED: Semaphore = Semaphore::new(0, 1);
static FINISHED: Semaphore = Semaphore::new(0, 1);
static INPUT: Mailbox = Mailbox::new();
static OUTPUT: Mailbox = Mailbox::new();
static PHASE: AtomicU32 = AtomicU32::new(0);

const PROBE_FP: u32 = 1.0f32.to_bits();
const SUPERVISOR_FP: u32 = 2.0f32.to_bits();

unsafe extern "C" {
    fn hepha_test_fp(value: u32, during: extern "C" fn()) -> u32;
}

pub fn run() {
    let value = Box::new(AtomicU32::new(7));
    let addr = value.as_ref() as *const AtomicU32 as usize;
    assert!((0x1000_0000..0x1000_8000).contains(&addr));
    assert_eq!(value.load(SeqCst), 7);
    drop(value);
    super::header(7, 1);

    let start = kernel::uptime_ticks();
    assert!(!TIMEOUT.take_for(2));
    assert!(kernel::uptime_ticks().wrapping_sub(start) >= 2);
    assert!(TIMEOUT.give());
    assert!(!TIMEOUT.give());
    assert!(TIMEOUT.try_take());
    assert!(!TIMEOUT.try_take());
    super::header(7, 3);

    let worker = kernel::spawn(worker, 1536, 20).expect("probe thread slot");
    assert!(START.give());
    assert!(STARTED.take_for(10));
    super::header(7, 7);

    // Both threads keep distinct values in s16 across real preemptions.
    assert_eq!(
        unsafe { hepha_test_fp(SUPERVISOR_FP, preemption_window) },
        SUPERVISOR_FP,
    );
    super::header(7, 31);

    for value in 0..8 {
        assert!(INPUT.send(value));
    }
    assert!(!INPUT.send(8));
    for value in 0..8 {
        assert_eq!(INPUT.receive(), value);
    }

    let current = kernel::current_thread().unwrap();
    kernel::notify(current).unwrap();
    kernel::notify(current).unwrap();
    kernel::take_notification();
    kernel::take_notification();

    // Let the worker block on its notification. It must run at priority 3
    // before this priority 4 supervisor continues.
    kernel::sleep(2);
    assert_eq!(PHASE.load(SeqCst), 2);
    kernel::notify_at_priority(worker, 3).unwrap();
    assert_eq!(PHASE.load(SeqCst), 3);

    assert!(INPUT.send(0x1234_5678));
    assert_eq!(OUTPUT.receive(), 0x1234_5678);
    super::header(7, 63);
    assert_eq!(kernel::notify(worker), Err(NotifyError::InvalidThread));
    super::header(7, 127);
}

extern "C" fn worker() -> ! {
    START.take();
    assert!(STARTED.give());
    assert_eq!(unsafe { hepha_test_fp(PROBE_FP, spin_until_preempted) }, PROBE_FP);
    assert!(FINISHED.give());
    kernel::take_notification();
    PHASE.store(3, SeqCst);
    let value = INPUT.receive();
    assert!(OUTPUT.send(value));
    kernel::finish_current();
}

extern "C" fn spin_until_preempted() {
    PHASE.store(1, SeqCst);
    while PHASE.load(SeqCst) == 1 {
        core::hint::spin_loop();
    }
}

extern "C" fn preemption_window() {
    let start = kernel::uptime_ticks();
    kernel::sleep(3);
    // The worker reached its non-yielding loop and is still in that loop when
    // SysTick makes this higher-priority supervisor runnable.
    assert_eq!(PHASE.load(SeqCst), 1);
    assert!(kernel::uptime_ticks().wrapping_sub(start) >= 3);
    super::header(7, 15);
    PHASE.store(2, SeqCst);
    FINISHED.take();
}

// Keep a value live across the callback while respecting the ARM ABI.
global_asm!(
    ".syntax unified",
    ".thumb",
    ".fpu fpv4-sp-d16",
    ".section .text.hepha_test_fp, \"ax\", %progbits",
    ".global hepha_test_fp",
    ".type hepha_test_fp,%function",
    ".thumb_func",
    "hepha_test_fp:",
    "push {{r4, lr}}",
    "vpush {{s16-s17}}",
    "vmov s16, r0",
    "blx r1",
    "vmov r0, s16",
    "vpop {{s16-s17}}",
    "pop {{r4, pc}}",
    ".size hepha_test_fp, . - hepha_test_fp",
);
