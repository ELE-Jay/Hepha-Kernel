use core::cell::{Cell, RefCell};
use cortex_m::{asm, interrupt::{self, CriticalSection, Mutex}};

use super::{NotifyError, Thread, arch, locked, request_if_needed, require_task};
use super::scheduler::Channel;

fn resumed_value(thread: Thread) -> Option<u32> {
    asm::isb();
    locked(|scheduler, _| scheduler.delivery(thread))
}

/// A fixed-capacity counting semaphore. Release is safe in an ISR.
pub struct Semaphore {
    count: Mutex<Cell<u32>>,
    max: u32,
}

impl Semaphore {
    pub const fn new(initial: u32, max: u32) -> Self {
        assert!(max > 0 && initial <= max);
        Self { count: Mutex::new(Cell::new(initial)), max }
    }

    fn channel(&self) -> Channel {
        Channel::Semaphore(self as *const Self as usize)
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
            let thread = scheduler.wait(self.channel(), timeout);
            arch::request_switch();
            Some(thread)
        });
        waiter.is_none_or(|thread| resumed_value(thread).is_some())
    }

    pub fn give(&self) -> bool {
        locked(|scheduler, cs| {
            if scheduler.deliver(self.channel(), 0) {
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

const MAILBOX_CAPACITY: usize = 8;

struct Queue {
    values: [u32; MAILBOX_CAPACITY],
    start: usize,
    len: usize,
}

impl Queue {
    fn pop(&mut self) -> Option<u32> {
        if self.len == 0 {
            return None;
        }
        let value = self.values[self.start];
        self.start = (self.start + 1) % MAILBOX_CAPACITY;
        self.len -= 1;
        Some(value)
    }
}

/// Eight FIFO words with direct delivery to the highest-priority waiting task.
pub struct Mailbox {
    queue: Mutex<RefCell<Queue>>,
}

impl Mailbox {
    pub const fn new() -> Self {
        Self {
            queue: Mutex::new(RefCell::new(Queue {
                values: [0; MAILBOX_CAPACITY], start: 0, len: 0,
            })),
        }
    }

    pub(super) fn channel(&self) -> Channel {
        Channel::Mailbox(self as *const Self as usize)
    }

    /// Send a word from a task or ISR. A full mailbox returns false.
    pub fn send(&self, value: u32) -> bool {
        locked(|scheduler, cs| self.send_locked(scheduler, cs, value))
    }

    pub(super) fn send_locked(&self, scheduler: &mut super::Scheduler, cs: &CriticalSection, value: u32) -> bool {
        if scheduler.deliver(self.channel(), value) {
            request_if_needed(scheduler);
            return true;
        }
        let mut queue = self.queue.borrow(cs).borrow_mut();
        if queue.len == MAILBOX_CAPACITY {
            return false;
        }
        let end = (queue.start + queue.len) % MAILBOX_CAPACITY;
        queue.values[end] = value;
        queue.len += 1;
        true
    }

    pub fn receive(&'static self) -> u32 {
        require_task();
        let delivery = locked(|scheduler, cs| {
            if let Some(value) = self.pop_locked(cs) {
                return Ok(value);
            }
            let thread = scheduler.wait(self.channel(), None);
            arch::request_switch();
            Err(thread)
        });
        match delivery {
            Ok(value) => value,
            Err(thread) => resumed_value(thread).expect("mailbox receiver has a word"),
        }
    }

    pub fn try_receive(&self) -> Option<u32> {
        interrupt::free(|cs| self.pop_locked(cs))
    }

    pub(super) fn pop_locked(&self, cs: &CriticalSection) -> Option<u32> {
        self.queue.borrow(cs).borrow_mut().pop()
    }
}

impl Default for Mailbox {
    fn default() -> Self {
        Self::new()
    }
}

/// Notify a particular task. Pending notifications are counted per task.
pub fn notify(thread: Thread) -> Result<(), NotifyError> {
    signal(thread, None)
}

/// Wake a task waiting for notification at the specified priority.
pub fn notify_at_priority(thread: Thread, priority: u8) -> Result<(), NotifyError> {
    signal(thread, Some(priority))
}

fn signal(thread: Thread, priority: Option<u8>) -> Result<(), NotifyError> {
    let result = locked(|scheduler, _| {
        scheduler.notify_thread(thread, priority)?;
        request_if_needed(scheduler);
        Ok(())
    });
    asm::isb();
    result
}

/// Consume a pending event or wait for this task to be notified.
pub fn take_notification() {
    require_task();
    let waiter = locked(|scheduler, _| {
        let waiter = scheduler.take_notification();
        if waiter.is_some() {
            arch::request_switch();
        }
        waiter
    });
    if let Some(thread) = waiter {
        assert!(resumed_value(thread).is_some());
    }
}
