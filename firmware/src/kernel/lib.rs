#![no_std]

//! Single-core preemptive kernel for Cortex-M4F.

extern crate alloc;

mod arch;
pub mod meldrt;
mod scheduler;
#[path = "../wasm/mod.rs"]
pub mod wasm;

use core::cell::{Cell, RefCell};
use cortex_m::{
    asm,
    interrupt::{self, CriticalSection, Mutex},
    peripheral::{SCB, scb::VectActive},
    register::primask,
};

pub use arch::Entry;
pub use scheduler::Thread;
use scheduler::{IDLE_PRIORITY, Scheduler};

static SCHEDULER: Mutex<RefCell<Scheduler>> = Mutex::new(RefCell::new(Scheduler::new()));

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

/// A fixed-capacity counting semaphore. A release is safe from a board ISR.
pub struct Semaphore {
    count: Mutex<Cell<u32>>,
    max: u32,
}

impl Semaphore {
    pub const fn new(initial: u32, max: u32) -> Self {
        assert!(max > 0 && initial <= max);
        Self { count: Mutex::new(Cell::new(initial)), max }
    }

    fn id(&self) -> usize {
        self as *const Self as usize
    }

    fn take_token(&self, cs: &CriticalSection) -> bool {
        let count = self.count.borrow(cs);
        if count.get() == 0 {
            return false;
        }
        count.set(count.get() - 1);
        true
    }

    pub fn try_take(&self) -> bool {
        interrupt::free(|cs| self.take_token(cs))
    }

    pub fn take(&'static self) {
        assert!(self.wait(None));
    }

    /// Try to acquire a token within a bounded number of ticks.
    pub fn take_for(&'static self, ticks: u32) -> bool {
        assert!(ticks <= i32::MAX as u32);
        if ticks == 0 {
            return self.try_take();
        }
        self.wait(Some(ticks))
    }

    fn wait(&'static self, timeout: Option<u32>) -> bool {
        require_task();
        let waiter = locked(|scheduler, cs| {
            if self.take_token(cs) {
                return None;
            }
            let thread = scheduler.wait(self.id(), timeout);
            arch::request_switch();
            Some(thread)
        });
        asm::isb();
        waiter.is_none_or(|thread| locked(|scheduler, _| scheduler.notified(thread)))
    }

    /// Wake the highest-priority waiter, or add a queued token if space allows.
    pub fn give(&self) -> bool {
        locked(|scheduler, cs| {
            if scheduler.notify(self.id()) {
                request_if_needed(scheduler);
                return true;
            }
            let count = self.count.borrow(cs);
            if count.get() == self.max {
                return false;
            }
            count.set(count.get() + 1);
            true
        })
    }
}

#[unsafe(no_mangle)]
extern "C" fn hepha_select_context(saved_sp: usize) -> usize {
    locked(|scheduler, _| scheduler.switch(saved_sp))
}
