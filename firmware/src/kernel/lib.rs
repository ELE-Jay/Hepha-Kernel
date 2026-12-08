#![no_std]

//! Single-core preemptive kernel for Cortex-M4F.

extern crate alloc;

mod arch;
#[cfg(feature = "coordination")]
pub mod coordination;
#[cfg(feature = "coordination")]
pub mod inference;
mod ipc;
pub mod meldrt;
mod scheduler;
pub mod user;
#[cfg(feature = "coordination")]
pub mod trace;
#[path = "../wasm/mod.rs"]
pub mod wasm;

use core::cell::RefCell;
use cortex_m::{
    asm,
    interrupt::{self, CriticalSection, Mutex},
    peripheral::{SCB, scb::VectActive},
    register::primask,
};

pub use arch::Entry;
pub use ipc::{Mailbox, Semaphore, notify, notify_at_priority, take_notification};
pub use scheduler::{NotifyError, Thread};
use scheduler::{IDLE_PRIORITY, Scheduler};

static SCHEDULER: Mutex<RefCell<Scheduler>> = Mutex::new(RefCell::new(Scheduler::new()));

#[cfg(feature = "phase2-resources")]
static SWITCH_COST: Mutex<RefCell<[u32; 5]>> = Mutex::new(RefCell::new([0; 5]));

fn locked<T>(operation: impl FnOnce(&mut Scheduler, &CriticalSection) -> T) -> T {
    interrupt::free(|cs| operation(&mut SCHEDULER.borrow(cs).borrow_mut(), cs))
}

fn request_if_needed(scheduler: &Scheduler) {
    if scheduler.needs_switch() {
        arch::request_switch();
    }
}

fn require_task() {
    assert!(SCB::vect_active() == VectActive::ThreadMode && primask::read().is_active());
}

pub fn in_task() -> bool {
    SCB::vect_active() == VectActive::ThreadMode
        && locked(|scheduler, _| scheduler.running().is_some())
}

/// Create a thread with a fixed stack. Smaller priority values run first.
pub fn spawn(entry: Entry, stack_bytes: usize, priority: u8) -> Option<Thread> {
    assert_eq!(SCB::vect_active(), VectActive::ThreadMode);
    assert!(stack_bytes >= 512 && priority != IDLE_PRIORITY);
    add_thread(entry, stack_bytes, priority)
}

fn add_thread(entry: Entry, stack_bytes: usize, priority: u8) -> Option<Thread> {
    locked(|scheduler, _| {
        let thread = scheduler.vacant(priority)?;
        let (sp, bottom, top) = arch::stack(entry, stack_bytes);
        scheduler.add(thread, sp, bottom, top, priority);
        request_if_needed(scheduler);
        Some(thread)
    })
}

extern "C" fn idle() -> ! {
    loop {
        asm::wfi();
    }
}

/// Start dispatch from the Cortex-M reset thread with interrupts masked.
pub fn start() -> ! {
    assert_eq!(SCB::vect_active(), VectActive::ThreadMode);
    assert!(primask::read().is_inactive());
    assert!(!in_task());
    user::initialize();
    add_thread(idle, 1024, IDLE_PRIORITY).expect("reserve a thread slot for idle");
    arch::start();
}

/// Call once from the board's periodic SysTick handler.
pub fn tick() {
    locked(|scheduler, _| {
        scheduler.advance_tick();
        request_if_needed(scheduler);
    });
}

pub fn uptime_ticks() -> u32 {
    locked(|scheduler, _| scheduler.now())
}

pub fn current_stack_bottom() -> usize {
    locked(|scheduler, _| scheduler.stack_bottom())
}

#[cfg(feature = "phase2-resources")]
pub fn stack_watermarks() -> [(usize, usize); scheduler::CAPACITY] {
    locked(|scheduler, _| scheduler.stack_ranges().map(|(bottom, top)| {
        // These are exclusive, fixed kernel allocations. Local IRQs remain masked
        // while the supervisor reads the paint without mutating live frames.
        let first = (bottom..top).step_by(4).find(|&word| unsafe {
            (word as *const u32).read_volatile() != arch::STACK_PAINT
        }).unwrap_or(top);
        (top-bottom, top-first)
    }))
}

#[cfg(feature = "phase2-resources")]
pub fn switch_costs() -> [u32; 5] {
    interrupt::free(|cs| *SWITCH_COST.borrow(cs).borrow())
}

pub fn yield_now() {
    require_task();
    locked(|scheduler, _| {
        scheduler.yield_now();
        request_if_needed(scheduler);
    });
    asm::isb();
}

/// Block the calling thread until its tick deadline.
pub fn sleep(ticks: u32) {
    assert!(ticks <= i32::MAX as u32);
    if ticks == 0 {
        yield_now();
        return;
    }
    require_task();
    locked(|scheduler, _| {
        scheduler.sleep(ticks);
        arch::request_switch();
    });
    asm::isb();
}

/// Let the next ready thread run before the caller. The deferral ends if
/// the recipient blocks, yields, or consumes its two-tick allowance.
pub fn handoff(recipient: Thread) -> bool {
    require_task();
    let accepted = locked(|scheduler, _| {
        let accepted = scheduler.offer_handoff(recipient);
        if accepted {
            arch::request_switch();
        }
        accepted
    });
    asm::isb();
    accepted
}

/// Apply MeldRT's released-checkpoint test before the kernel offers the CPU.
pub fn inference_checkpoint(recipient: Thread, state: meldrt::ReadyPair, release_us: u32) -> bool {
    meldrt::meldrt_joint_released_checkpoint_pair(state, release_us) == 1
        && handoff(recipient)
}

pub fn current_thread() -> Option<Thread> {
    if SCB::vect_active() == VectActive::ThreadMode {
        locked(|scheduler, _| scheduler.running())
    } else {
        None
    }
}

/// End the calling task. The fixed stack stays reserved until reset.
pub fn finish_current() -> ! {
    require_task();
    locked(|scheduler, _| {
        scheduler.finish();
        arch::request_switch();
    });
    asm::isb();
    loop {
        asm::wfi();
    }
}

#[unsafe(no_mangle)]
extern "C" fn hepha_select_context(saved_sp: usize) -> usize {
    locked(|scheduler, cs| {
        #[cfg(feature = "phase2-resources")]
        let (stamp, was_idle) = (cortex_m::peripheral::DWT::cycle_count(), scheduler.idle_running());
        let previous = scheduler.running();
        let next_sp = scheduler.switch(saved_sp);
        #[cfg(feature = "coordination")]
        if previous != scheduler.running() {
            if let Some(old) = previous {
                if scheduler.is_ready(old) {
                    trace::task(trace::Kind::Preempt, old, 0);
                }
            }
            trace::task(trace::Kind::Dispatch, scheduler.running().unwrap(), 0);
        }
        user::restore_context(scheduler, cs, previous, next_sp);
        #[cfg(feature = "phase2-resources")]
        {
            let cost = cortex_m::peripheral::DWT::cycle_count().wrapping_sub(stamp);
            let mut stats = SWITCH_COST.borrow(cs).borrow_mut();
            stats[0] += 1;
            stats[1] = stats[1].saturating_add(cost);
            stats[2] = stats[2].max(cost);
            if was_idle {
                stats[3] = stats[3].saturating_add(stamp.wrapping_sub(stats[4]));
            }
            stats[4] = stamp;
        }
        next_sp
    })
}
