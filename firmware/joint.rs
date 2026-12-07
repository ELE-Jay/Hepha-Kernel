//! A bounded dispatch hint consumed at the kernel scheduling decision.

extern crate alloc;
use alloc::{boxed::Box, sync::Arc};
use core::sync::atomic::{AtomicBool, Ordering::Relaxed};
use crate::rtthread_rt::rtdef::ThreadState;
use crate::rtthread_rt::thread::{
    PrioritySchedulingPolicy, RT_SCHEDULER, RT_THREAD_PRIORITY_TABLE, RtThread,
    SchedulingPolicy, rt_schedule,
};

static FOLLOW_UP: AtomicBool = AtomicBool::new(false);
static DEFERRED_TO_SENDER: AtomicBool = AtomicBool::new(false);

struct JointPolicy {
    inference: Arc<RtThread>,
    sender: Arc<RtThread>,
}

impl SchedulingPolicy for JointPolicy {
    fn select_next_thread(
        &self,
        current: &Option<Arc<RtThread>>,
    ) -> Option<(Arc<RtThread>, bool)> {
        let selection = PrioritySchedulingPolicy.select_next_thread(current);
        if !FOLLOW_UP.swap(false, Relaxed) {
            return selection;
        }
        let running = current.as_ref()?;
        let (chosen, remains_ready) = selection.as_ref()?;
        if !remains_ready || !Arc::ptr_eq(running, &self.inference)
            || !Arc::ptr_eq(chosen, running)
        {
            return selection;
        }
        let ready = RT_THREAD_PRIORITY_TABLE.exclusive_session(|table| {
            table.get_thread(table.get_highest_priority())
        });
        if let Some(next) = ready {
            if Arc::ptr_eq(&next, &self.sender)
                && next.inner.exclusive_access().stat.get_stat() == ThreadState::Ready as u8
            {
                DEFERRED_TO_SENDER.store(true, Relaxed);
                return Some((next, true));
            }
        }
        selection
    }

    fn get_policy_name(&self) -> &'static str {
        "MeldRT inference checkpoint"
    }
}

pub fn install(inference: Arc<RtThread>, sender: Arc<RtThread>) {
    RT_SCHEDULER.exclusive_access()
        .set_scheduling_policy(Box::new(JointPolicy { inference, sender }));
}

pub fn checkpoint(follow_up: bool) -> bool {
    // Publish and let the kernel decide atomically with respect to SysTick.
    // PendSV runs when the guard restores interrupts.
    cortex_m::interrupt::free(|_| {
        DEFERRED_TO_SENDER.store(false, Relaxed);
        FOLLOW_UP.store(follow_up, Relaxed);
        rt_schedule();
    });
    DEFERRED_TO_SENDER.load(Relaxed)
}
