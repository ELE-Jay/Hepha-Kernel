pub(crate) const CAPACITY: usize = 8;
pub(crate) const IDLE_PRIORITY: u8 = u8::MAX;
const QUANTUM: u16 = 200;
const HANDOFF_TICKS: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Thread(usize);

#[cfg(any(target_arch = "arm", target_arch = "xtensa"))]
impl Thread {
    pub(crate) fn index(self) -> usize {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotifyError {
    InvalidThread,
    Full,
    NotWaiting,
    InvalidPriority,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Channel {
    Semaphore(usize),
    Mailbox(usize),
    Notification,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Empty,
    Ready,
    Sleeping(u32),
    Waiting {
        channel: Channel,
        deadline: Option<u32>,
    },
    Finished,
}

#[derive(Clone, Copy)]
struct Task {
    state: State,
    saved_sp: usize,
    stack_bottom: usize,
    stack_top: usize,
    priority: u8,
    order: u64,
    delivery: Option<u32>,
    notifications: u8,
}

impl Task {
    const EMPTY: Self = Self {
        state: State::Empty,
        saved_sp: 0,
        stack_bottom: 0,
        stack_top: 0,
        priority: IDLE_PRIORITY,
        order: 0,
        delivery: None,
        notifications: 0,
    };

    fn rank(self) -> (u8, u64) {
        (self.priority, self.order)
    }
}

struct Handoff {
    donor: Thread,
    recipient: Thread,
    ticks_left: u8,
}

pub(crate) struct Scheduler {
    tasks: [Task; CAPACITY],
    running: Option<Thread>,
    handoff: Option<Handoff>,
    tick: u32,
    next_order: u64,
    slice: u16,
}

impl Scheduler {
    pub(crate) const fn new() -> Self {
        Self {
            tasks: [Task::EMPTY; CAPACITY],
            running: None,
            handoff: None,
            tick: 0,
            next_order: 0,
            slice: QUANTUM,
        }
    }

    pub(crate) fn vacant(&self, priority: u8) -> Option<Thread> {
        let last = CAPACITY - 1;
        if priority == IDLE_PRIORITY {
            return (self.tasks[last].state == State::Empty).then_some(Thread(last));
        }
        self.tasks[..last].iter()
            .position(|task| task.state == State::Empty)
            .map(Thread)
    }

    pub(crate) fn add(&mut self, thread: Thread, sp: usize, bottom: usize, top: usize, priority: u8) {
        let order = self.next_order();
        self.tasks[thread.0] = Task {
            state: State::Ready,
            saved_sp: sp,
            stack_bottom: bottom,
            stack_top: top,
            priority,
            order,
            delivery: None,
            notifications: 0,
        };
        #[cfg(feature = "coordination")]
        super::trace::task(super::trace::Kind::Ready, thread, u32::from(priority));
    }

    fn next_order(&mut self) -> u64 {
        self.next_order += 1;
        self.next_order
    }

    fn ready_except(&self, skip: Option<Thread>) -> Option<Thread> {
        self.tasks.iter().enumerate()
            .filter(|(index, task)| Some(Thread(*index)) != skip && task.state == State::Ready)
            .min_by_key(|(_, task)| task.rank())
            .map(|(index, _)| Thread(index))
    }

    fn next(&self) -> Option<Thread> {
        self.ready_except(self.handoff.as_ref().map(|handoff| handoff.donor))
    }

    pub(crate) fn running(&self) -> Option<Thread> {
        self.running
    }

    #[cfg(feature = "phase2-resources")]
    pub(crate) fn stack_ranges(&self) -> [(usize, usize); CAPACITY] {
        self.tasks.map(|task| (task.stack_bottom, task.stack_top))
    }

    #[cfg(feature = "phase2-resources")]
    pub(crate) fn idle_running(&self) -> bool {
        self.running == Some(Thread(CAPACITY-1))
    }

    #[cfg(target_arch = "xtensa")]
    pub(crate) fn runnable_work(&self) -> usize {
        self.tasks.iter().filter(|task| task.state == State::Ready
                                 && task.priority != IDLE_PRIORITY).count()
    }

    #[cfg(feature = "coordination")]
    pub(crate) fn is_ready(&self, thread: Thread) -> bool {
        self.tasks[thread.0].state == State::Ready
    }

    #[cfg(feature = "coordination")]
    pub(crate) fn accepts_job(&self, thread: Thread) -> bool {
        let task = &self.tasks[thread.0];
        task.priority != IDLE_PRIORITY && !matches!(task.state, State::Empty | State::Finished)
    }

    #[cfg(feature = "coordination")]
    pub(crate) fn coordination_successor(&self) -> Option<Thread> {
        let current = self.running?;
        if self.handoff.is_some() || self.next() != Some(current) {
            return None;
        }
        let candidate = self.ready_except(Some(current))?;
        (self.tasks[candidate.0].priority != IDLE_PRIORITY).then_some(candidate)
    }

    #[cfg(feature = "coordination")]
    pub(crate) fn masks(&self) -> (u32, u32) {
        let mut ready = 0;
        let mut blocked = 0;
        for (slot, task) in self.tasks.iter().enumerate() {
            match task.state {
                State::Ready => ready |= 1 << slot,
                State::Sleeping(_) | State::Waiting { .. } => blocked |= 1 << slot,
                _ => (),
            }
        }
        (ready, blocked)
    }

    pub(crate) fn needs_switch(&self) -> bool {
        self.running.is_some() && self.running != self.next()
    }

    pub(crate) fn switch(&mut self, saved_sp: usize) -> usize {
        if let Some(current) = self.running {
            let task = &mut self.tasks[current.0];
            if task.state != State::Finished {
                assert!((task.stack_bottom..task.stack_top).contains(&saved_sp));
                task.saved_sp = saved_sp;
            }
        }
        let selected = self.next().expect("idle thread is ready");
        if self.running != Some(selected) {
            self.slice = QUANTUM;
        }
        self.running = Some(selected);
        self.tasks[selected.0].saved_sp
    }

    pub(crate) fn stack_bottom(&self) -> usize {
        self.running.map_or(0, |thread| self.tasks[thread.0].stack_bottom)
    }

    pub(crate) fn now(&self) -> u32 {
        self.tick
    }

    fn park(&mut self, state: State) -> Thread {
        let thread = self.running.expect("thread context required");
        self.end_handoff(thread);
        let order = self.next_order();
        let task = &mut self.tasks[thread.0];
        task.state = state;
        task.order = order;
        task.delivery = None;
        #[cfg(feature = "coordination")]
        {
            use super::trace::{self, Kind};
            let event = match state {
                State::Finished => Kind::ThreadExit,
                _ => Kind::Block,
            };
            let reason = match state {
                State::Sleeping(_) => 1,
                State::Waiting { channel: Channel::Semaphore(_), .. } => 2,
                State::Waiting { channel: Channel::Mailbox(_), .. } => 3,
                State::Waiting { channel: Channel::Notification, .. } => 4,
                _ => 0,
            };
            trace::task(event, thread, reason);
        }
        thread
    }

    pub(crate) fn sleep(&mut self, ticks: u32) {
        self.park(State::Sleeping(self.tick.wrapping_add(ticks)));
    }

    pub(crate) fn wait(&mut self, channel: Channel, ticks: Option<u32>) -> Thread {
        self.park(State::Waiting {
            channel,
            deadline: ticks.map(|ticks| self.tick.wrapping_add(ticks)),
        })
    }

    pub(crate) fn delivery(&mut self, thread: Thread) -> Option<u32> {
        assert_eq!(self.running, Some(thread));
        self.tasks[thread.0].delivery.take()
    }

    pub(crate) fn deliver(&mut self, channel: Channel, value: u32) -> bool {
        let waiter = self.tasks.iter().enumerate()
            .filter(|(_, task)| matches!(task.state, State::Waiting { channel: waiting, .. } if waiting == channel))
            .min_by_key(|(_, task)| task.rank())
            .map(|(index, _)| index);
        if let Some(index) = waiter {
            self.make_ready(index, Some(value));
            true
        } else {
            false
        }
    }

    pub(crate) fn take_notification(&mut self) -> Option<Thread> {
        let running = self.running.expect("thread context required");
        let task = &mut self.tasks[running.0];
        if task.notifications > 0 {
            task.notifications -= 1;
            return None;
        }
        Some(self.wait(Channel::Notification, None))
    }

    #[cfg(target_arch = "xtensa")]
    pub(crate) fn set_worker_priority(&mut self, thread: Thread, priority: u8) {
        let actor = &mut self.tasks[thread.0];
        assert!(!matches!(actor.state, State::Empty | State::Finished)
                && actor.priority != IDLE_PRIORITY && priority != IDLE_PRIORITY);
        actor.priority = priority;
    }

    pub(crate) fn notify_thread(&mut self, thread: Thread, priority: Option<u8>) -> Result<(), NotifyError> {
        let task = &mut self.tasks[thread.0];
        if matches!(task.state, State::Empty | State::Finished) || task.priority == IDLE_PRIORITY {
            return Err(NotifyError::InvalidThread);
        }
        if matches!(task.state, State::Waiting { channel: Channel::Notification, .. }) {
            if let Some(priority) = priority {
                if priority == IDLE_PRIORITY {
                    return Err(NotifyError::InvalidPriority);
                }
                task.priority = priority;
            }
            self.make_ready(thread.0, Some(0));
        } else if priority.is_some() {
            return Err(NotifyError::NotWaiting);
        } else {
            task.notifications = task.notifications.checked_add(1).ok_or(NotifyError::Full)?;
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self) {
        let thread = self.park(State::Finished);
        self.tasks[thread.0].notifications = 0;
        #[cfg(feature = "coordination")]
        super::coordination::retire_owner(thread);
    }

    fn make_ready(&mut self, index: usize, delivery: Option<u32>) {
        let order = self.next_order();
        let task = &mut self.tasks[index];
        task.state = State::Ready;
        task.order = order;
        task.delivery = delivery;
        #[cfg(feature = "coordination")]
        super::trace::task(super::trace::Kind::Resume, Thread(index), 0);
    }

    fn end_handoff(&mut self, thread: Thread) {
        if self.handoff.as_ref().is_some_and(|handoff| handoff.recipient == thread) {
            self.handoff = None;
        }
    }

    pub(crate) fn offer_handoff(&mut self, recipient: Thread) -> bool {
        self.offer_handoff_for(recipient, HANDOFF_TICKS)
    }

    pub(crate) fn offer_handoff_for(&mut self, recipient: Thread, ticks: u8) -> bool {
        let donor = self.running.expect("thread context required");
        if ticks == 0 || self.handoff.is_some()
            || self.next() != Some(donor)
            || self.ready_except(Some(donor)) != Some(recipient)
            || self.tasks[recipient.0].priority == IDLE_PRIORITY
        {
            return false;
        }
        self.handoff = Some(Handoff { donor, recipient, ticks_left: ticks });
        true
    }

    pub(crate) fn yield_now(&mut self) {
        let running = self.running.expect("thread context required");
        self.end_handoff(running);
        self.tasks[running.0].order = self.next_order();
        self.slice = QUANTUM;
    }

    pub(crate) fn advance_tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        for index in 0..self.tasks.len() {
            let deadline = match self.tasks[index].state {
                State::Sleeping(at) => Some(at),
                State::Waiting { deadline, .. } => deadline,
                _ => None,
            };
            if deadline.is_some_and(|at| self.tick.wrapping_sub(at) as i32 >= 0) {
                self.make_ready(index, None);
            }
        }
        // A higher-priority thread may preempt the recipient. Charge only
        // ticks during which the recipient is the running thread.
        if let Some(handoff) = &mut self.handoff {
            if Some(handoff.recipient) == self.running {
                handoff.ticks_left -= 1;
                if handoff.ticks_left == 0 {
                    self.handoff = None;
                }
            }
        }
        if let Some(thread) = self.running {
            if self.tasks[thread.0].state == State::Ready {
                self.slice -= 1;
                if self.slice == 0 {
                    self.yield_now();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(scheduler: &mut Scheduler, priority: u8) -> Thread {
        let thread = scheduler.vacant(priority).unwrap();
        let bottom = 1000 + thread.0 * 100;
        scheduler.add(thread, bottom + 40, bottom, bottom + 100, priority);
        thread
    }

    fn dispatch(scheduler: &mut Scheduler) -> Thread {
        let saved = scheduler.running.map_or(0, |current| scheduler.tasks[current.0].saved_sp);
        scheduler.switch(saved);
        scheduler.running.unwrap()
    }

    #[test]
    fn wake_order_uses_priority_before_arrival() {
        let mut scheduler = Scheduler::new();
        let low = task(&mut scheduler, 9);
        let idle = task(&mut scheduler, IDLE_PRIORITY);
        assert_eq!(dispatch(&mut scheduler), low);
        scheduler.wait(Channel::Semaphore(1), None);
        assert_eq!(dispatch(&mut scheduler), idle);
        let high = task(&mut scheduler, 1);
        assert_eq!(dispatch(&mut scheduler), high);
        scheduler.wait(Channel::Semaphore(1), None);
        assert_eq!(dispatch(&mut scheduler), idle);
        assert!(scheduler.deliver(Channel::Semaphore(1), 0));
        assert_eq!(dispatch(&mut scheduler), high);
        assert_eq!(scheduler.delivery(high), Some(0));
        assert!(scheduler.deliver(Channel::Semaphore(1), 0));
    }

    #[test]
    fn timeout_wrap_and_late_notification_are_distinct() {
        let mut scheduler = Scheduler::new();
        scheduler.tick = u32::MAX - 1;
        let high = task(&mut scheduler, 1);
        let idle = task(&mut scheduler, IDLE_PRIORITY);
        assert_eq!(dispatch(&mut scheduler), high);
        scheduler.wait(Channel::Semaphore(1), Some(3));
        assert_eq!(dispatch(&mut scheduler), idle);
        scheduler.advance_tick();
        scheduler.advance_tick();
        assert!(!scheduler.needs_switch());
        scheduler.advance_tick();
        assert!(scheduler.needs_switch());
        assert_eq!(dispatch(&mut scheduler), high);
        assert_eq!(scheduler.delivery(high), None);
        assert!(!scheduler.deliver(Channel::Semaphore(1), 0));
    }

    #[test]
    fn equal_priority_threads_go_to_back_on_quantum_expiration() {
        let mut scheduler = Scheduler::new();
        let first = task(&mut scheduler, 3);
        let second = task(&mut scheduler, 3);
        assert_eq!(dispatch(&mut scheduler), first);
        for _ in 0..QUANTUM {
            scheduler.advance_tick();
        }
        assert_eq!(dispatch(&mut scheduler), second);
    }

    #[test]
    fn handoff_keeps_higher_priority_work_and_expires() {
        let mut scheduler = Scheduler::new();
        let donor = task(&mut scheduler, 3);
        let recipient = task(&mut scheduler, 4);
        assert_eq!(dispatch(&mut scheduler), donor);
        assert!(scheduler.offer_handoff(recipient));
        let high = task(&mut scheduler, 1);
        assert_eq!(dispatch(&mut scheduler), high);
        scheduler.sleep(5);
        assert_eq!(dispatch(&mut scheduler), recipient);
        for _ in 0..HANDOFF_TICKS {
            scheduler.advance_tick();
        }
        assert_eq!(dispatch(&mut scheduler), donor);
    }

    #[test]
    fn handoff_for_a_longer_stage_still_expires() {
        let mut scheduler = Scheduler::new();
        let donor = task(&mut scheduler, 3);
        let recipient = task(&mut scheduler, 4);
        assert_eq!(dispatch(&mut scheduler), donor);
        assert!(scheduler.offer_handoff_for(recipient, 9));
        assert_eq!(dispatch(&mut scheduler), recipient);
        for _ in 0..8 {
            scheduler.advance_tick();
            assert!(!scheduler.needs_switch());
        }
        scheduler.advance_tick();
        assert_eq!(dispatch(&mut scheduler), donor);
    }

    #[test]
    fn mailbox_value_is_delivered_only_to_its_highest_priority_receiver() {
        let mut scheduler = Scheduler::new();
        let high = task(&mut scheduler, 1);
        let low = task(&mut scheduler, 2);
        let idle = task(&mut scheduler, IDLE_PRIORITY);
        let mailbox = Channel::Mailbox(7);
        assert_eq!(dispatch(&mut scheduler), high);
        scheduler.wait(mailbox, None);
        assert_eq!(dispatch(&mut scheduler), low);
        scheduler.wait(mailbox, None);
        assert_eq!(dispatch(&mut scheduler), idle);
        assert!(!scheduler.deliver(Channel::Semaphore(7), 88));
        assert!(scheduler.deliver(mailbox, 0));
        assert_eq!(dispatch(&mut scheduler), high);
        assert_eq!(scheduler.delivery(high), Some(0));
        assert_eq!(scheduler.delivery(high), None);
        assert!(scheduler.deliver(mailbox, 42));
        scheduler.finish();
        assert_eq!(dispatch(&mut scheduler), low);
        assert_eq!(scheduler.delivery(low), Some(42));
        assert_eq!(scheduler.notify_thread(high, None), Err(NotifyError::InvalidThread));
    }

    #[test]
    fn retired_task_can_switch_without_saving_its_invalid_stack() {
        let mut scheduler = Scheduler::new();
        let retired = task(&mut scheduler, 1);
        let ready = task(&mut scheduler, 2);
        assert_eq!(dispatch(&mut scheduler), retired);
        scheduler.finish();
        assert_eq!(scheduler.switch(0), scheduler.tasks[ready.0].saved_sp);
        assert_eq!(scheduler.running(), Some(ready));
        assert_eq!(scheduler.notify_thread(retired, None), Err(NotifyError::InvalidThread));
    }

    #[test]
    fn queued_notifications_and_priority_change_follow_wait_state() {
        let mut scheduler = Scheduler::new();
        let high = task(&mut scheduler, 1);
        let low = task(&mut scheduler, 2);
        assert_eq!(dispatch(&mut scheduler), high);
        assert_eq!(scheduler.notify_thread(high, Some(0)), Err(NotifyError::NotWaiting));
        for _ in 0..u8::MAX {
            scheduler.notify_thread(high, None).unwrap();
        }
        assert_eq!(scheduler.notify_thread(high, None), Err(NotifyError::Full));
        for _ in 0..u8::MAX {
            assert_eq!(scheduler.take_notification(), None);
        }
        assert_eq!(scheduler.take_notification(), Some(high));
        assert_eq!(dispatch(&mut scheduler), low);
        assert_eq!(scheduler.notify_thread(high, Some(IDLE_PRIORITY)), Err(NotifyError::InvalidPriority));
        assert_eq!(scheduler.notify_thread(high, Some(0)), Ok(()));
        assert_eq!(dispatch(&mut scheduler), high);
        assert_eq!(scheduler.delivery(high), Some(0));
        assert_eq!(scheduler.tasks[high.0].priority, 0);
    }

}
