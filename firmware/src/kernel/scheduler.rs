pub(crate) const CAPACITY: usize = 8;
pub(crate) const IDLE_PRIORITY: u8 = u8::MAX;
const QUANTUM: u16 = 200;
const HANDOFF_TICKS: u8 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Thread(usize);

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Empty,
    Ready,
    Sleeping(u32),
    Waiting {
        semaphore: usize,
        deadline: Option<u32>,
    },
}

#[derive(Clone, Copy)]
struct Task {
    state: State,
    saved_sp: usize,
    stack_bottom: usize,
    stack_top: usize,
    priority: u8,
    order: u64,
    notified: bool,
}

impl Task {
    const EMPTY: Self = Self {
        state: State::Empty,
        saved_sp: 0,
        stack_bottom: 0,
        stack_top: 0,
        priority: IDLE_PRIORITY,
        order: 0,
        notified: false,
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
            notified: false,
        };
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

    pub(crate) fn needs_switch(&self) -> bool {
        self.running.is_some() && self.running != self.next()
    }

    pub(crate) fn switch(&mut self, saved_sp: usize) -> usize {
        if let Some(current) = self.running {
            let task = &mut self.tasks[current.0];
            assert!((task.stack_bottom..task.stack_top).contains(&saved_sp));
            task.saved_sp = saved_sp;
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
        task.notified = false;
        thread
    }

    pub(crate) fn sleep(&mut self, ticks: u32) {
        self.park(State::Sleeping(self.tick.wrapping_add(ticks)));
    }

    pub(crate) fn wait(&mut self, semaphore: usize, ticks: Option<u32>) -> Thread {
        self.park(State::Waiting {
            semaphore,
            deadline: ticks.map(|ticks| self.tick.wrapping_add(ticks)),
        })
    }

    pub(crate) fn notified(&self, thread: Thread) -> bool {
        assert_eq!(self.running, Some(thread));
        self.tasks[thread.0].notified
    }

    pub(crate) fn notify(&mut self, semaphore: usize) -> bool {
        let waiter = self.tasks.iter().enumerate()
            .filter(|(_, task)| matches!(task.state, State::Waiting { semaphore: gate, .. } if gate == semaphore))
            .min_by_key(|(_, task)| task.rank())
            .map(|(index, _)| index);
        if let Some(index) = waiter {
            self.make_ready(index, true);
            true
        } else {
            false
        }
    }

    fn make_ready(&mut self, index: usize, notified: bool) {
        let order = self.next_order();
        let task = &mut self.tasks[index];
        task.state = State::Ready;
        task.order = order;
        task.notified = notified;
    }

    fn end_handoff(&mut self, thread: Thread) {
        if self.handoff.as_ref().is_some_and(|handoff| handoff.recipient == thread) {
            self.handoff = None;
        }
    }

    pub(crate) fn offer_handoff(&mut self, recipient: Thread) -> bool {
        let donor = self.running.expect("thread context required");
        if self.handoff.is_some()
            || self.next() != Some(donor)
            || self.ready_except(Some(donor)) != Some(recipient)
            || self.tasks[recipient.0].priority == IDLE_PRIORITY
        {
            return false;
        }
        self.handoff = Some(Handoff { donor, recipient, ticks_left: HANDOFF_TICKS });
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
                self.make_ready(index, false);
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
        scheduler.wait(1, None);
        assert_eq!(dispatch(&mut scheduler), idle);
        let high = task(&mut scheduler, 1);
        assert_eq!(dispatch(&mut scheduler), high);
        scheduler.wait(1, None);
        assert_eq!(dispatch(&mut scheduler), idle);
        assert!(scheduler.notify(1));
        assert_eq!(dispatch(&mut scheduler), high);
        assert!(scheduler.notified(high));
        assert!(scheduler.notify(1));
    }

    #[test]
    fn timeout_wrap_and_late_notification_are_distinct() {
        let mut scheduler = Scheduler::new();
        scheduler.tick = u32::MAX - 1;
        let high = task(&mut scheduler, 1);
        let idle = task(&mut scheduler, IDLE_PRIORITY);
        assert_eq!(dispatch(&mut scheduler), high);
        scheduler.wait(1, Some(3));
        assert_eq!(dispatch(&mut scheduler), idle);
        scheduler.advance_tick();
        scheduler.advance_tick();
        assert!(!scheduler.needs_switch());
        scheduler.advance_tick();
        assert!(scheduler.needs_switch());
        assert_eq!(dispatch(&mut scheduler), high);
        assert!(!scheduler.notified(high));
        assert!(!scheduler.notify(1));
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
}
