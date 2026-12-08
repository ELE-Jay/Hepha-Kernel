//! Kernel-side execution contract for an interruptible inference request.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Quality {
    Full,
    MinimumMargin(u32),
}

#[derive(Clone, Copy)]
pub struct Plan {
    pub units: u16,
    pub early_exit_after: Option<u16>,
    pub quality: Quality,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Ready,
    Running,
    Refining,
    Suspended,
    EarlyExited,
    Completed,
    DeadlineMissed,
    Failed,
}

impl Status {
    pub(crate) fn succeeded(self) -> bool {
        matches!(self, Self::EarlyExited | Self::Completed)
    }

    pub(crate) fn terminal(self) -> bool {
        self.succeeded() || matches!(self, Self::Failed | Self::DeadlineMissed)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TransitionError {
    InvalidPlan,
    BadBoundary,
    BadState,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Continuation {
    pub completed_units: u16,
    pub activation_bytes: u16,
}

#[derive(Clone, Copy)]
pub(crate) struct Execution {
    plan: Plan,
    pub(crate) status: Status,
    completed: u16,
    pub(crate) elapsed_cycles: u32,
    saved: Option<Continuation>,
}

impl Execution {
    pub(crate) fn admit(plan: Plan) -> Result<Self, TransitionError> {
        if plan.units == 0 || plan.early_exit_after.is_some_and(|after| after == 0 || after >= plan.units)
            || (matches!(plan.quality, Quality::MinimumMargin(_)) && plan.early_exit_after.is_none())
        {
            return Err(TransitionError::InvalidPlan);
        }
        Ok(Self { plan, status: Status::Ready, completed: 0, elapsed_cycles: 0, saved: None })
    }

    pub(crate) fn start(&mut self, expired: bool) -> Result<Status, TransitionError> {
        if !matches!(self.status, Status::Ready | Status::Refining) {
            return Err(TransitionError::BadState);
        }
        self.status = if expired { Status::DeadlineMissed } else { Status::Running };
        Ok(self.status)
    }

    pub(crate) fn suspend(&mut self, continuation: Continuation) -> Result<(), TransitionError> {
        if self.status != Status::Refining || self.completed != continuation.completed_units
            || continuation.activation_bytes == 0
        {
            return Err(TransitionError::BadBoundary);
        }
        self.saved = Some(continuation);
        self.status = Status::Suspended;
        Ok(())
    }

    pub(crate) fn resume(&mut self, continuation: Continuation, expired: bool)
        -> Result<Status, TransitionError>
    {
        if self.status != Status::Suspended || self.saved != Some(continuation) {
            return Err(TransitionError::BadBoundary);
        }
        self.saved = None;
        self.status = if expired { Status::DeadlineMissed } else { Status::Refining };
        Ok(self.status)
    }

    pub(crate) fn cancel(&mut self) -> Result<(), TransitionError> {
        if self.status.terminal() {
            return Err(TransitionError::BadState);
        }
        self.status = Status::Failed;
        self.saved = None;
        Ok(())
    }

    #[cfg(feature = "phase3-protected")]
    pub(crate) fn planned_units(&self) -> u16 {
        self.plan.units
    }

    pub(crate) fn checkpoint(
        &mut self, completed: u16, margin: Option<u32>, cycles: u32, expired: bool,
    ) -> Result<Status, TransitionError> {
        if self.status != Status::Running {
            return Err(TransitionError::BadState);
        }
        let at_exit = self.plan.early_exit_after == Some(completed);
        if self.completed.checked_add(1) != Some(completed) || completed > self.plan.units
            || margin.is_some() && !at_exit
            || at_exit && matches!(self.plan.quality, Quality::MinimumMargin(_)) && margin.is_none()
        {
            return Err(TransitionError::BadBoundary);
        }
        self.completed = completed;
        self.elapsed_cycles = self.elapsed_cycles.saturating_add(cycles);
        self.status = if expired {
            Status::DeadlineMissed
        } else if matches!((self.plan.quality, margin),
                          (Quality::MinimumMargin(floor), Some(value)) if value >= floor) {
            Status::EarlyExited
        } else if completed == self.plan.units {
            Status::Completed
        } else {
            Status::Refining
        };
        Ok(self.status)
    }
}

/// Compare the latest completion of a running segment and a registered peer.
/// All times are relative to the decision point and use the same unit.
#[cfg(any(target_arch = "xtensa", test))]
pub(crate) fn migration_gain(remaining: u32, peer_release: u32, peer_work: u32,
                             transfer: u32) -> u32 {
    let stay = remaining.max(peer_release).saturating_add(peer_work);
    let move_job = remaining.saturating_add(transfer);
    let move_peer = peer_release.saturating_add(peer_work);
    stay.saturating_sub(move_job.max(move_peer))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plan(quality: Quality) -> Execution {
        Execution::admit(Plan { units: 3, early_exit_after: Some(2), quality }).unwrap()
    }

    #[test]
    fn accepts_only_the_declared_exit_and_margin() {
        let mut job = plan(Quality::MinimumMargin(41));
        job.start(false).unwrap();
        assert_eq!(job.checkpoint(1, Some(99), 90, false), Err(TransitionError::BadBoundary));
        assert_eq!(job.checkpoint(1, None, 90, false), Ok(Status::Refining));
        job.start(false).unwrap();
        assert_eq!(job.checkpoint(2, Some(41), 10, false), Ok(Status::EarlyExited));
        assert_eq!(job.elapsed_cycles, 100);
        assert!(job.start(false).is_err());
    }

    #[test]
    fn insufficient_margin_and_full_policy_reach_the_last_exit() {
        for quality in [Quality::MinimumMargin(41), Quality::Full] {
            let mut job = plan(quality);
            for (unit, margin) in [(1, None), (2, Some(40)), (3, None)] {
                job.start(false).unwrap();
                job.checkpoint(unit, margin, 10, false).unwrap();
            }
            assert_eq!(job.status, Status::Completed);
        }
    }

    #[test]
    fn crossed_deadline_does_not_publish_an_early_result() {
        let mut job = plan(Quality::MinimumMargin(41));
        job.start(false).unwrap();
        job.checkpoint(1, None, 90, false).unwrap();
        job.start(false).unwrap();
        assert_eq!(job.checkpoint(2, Some(99), 90, true), Ok(Status::DeadlineMissed));
        assert!(job.status.terminal());
        assert!(!job.status.succeeded());
    }

    #[test]
    fn resume_consumes_the_cursor_and_continues_without_repeating_units() {
        let mut job = plan(Quality::Full);
        for unit in 1..3 {
            job.start(false).unwrap();
            job.checkpoint(unit, None, 17, false).unwrap();
            let saved = Continuation { completed_units: unit, activation_bytes: 426 };
            assert!(job.suspend(Continuation {completed_units: unit+1, ..saved}).is_err());
            job.suspend(saved).unwrap();
            assert_eq!(job.status, Status::Suspended);
            assert!(job.start(false).is_err());
            assert!(job.resume(Continuation {activation_bytes: 427, ..saved}, false).is_err());
            job.resume(saved, false).unwrap();
            assert!(job.resume(saved, false).is_err());
        }
        job.start(false).unwrap();
        assert!(job.checkpoint(2, None, 17, false).is_err());
        assert_eq!(job.checkpoint(3, None, 17, false), Ok(Status::Completed));
        assert_eq!(job.elapsed_cycles, 51);
    }

    #[test]
    fn expired_and_cancelled_checkpoints_cannot_restart() {
        for expired in [false, true] {
            let mut job = plan(Quality::Full);
            job.start(false).unwrap();
            job.checkpoint(1, None, 17, false).unwrap();
            let saved = Continuation { completed_units: 1, activation_bytes: 426 };
            job.suspend(saved).unwrap();
            if expired {
                assert_eq!(job.resume(saved, true), Ok(Status::DeadlineMissed));
            } else {
                job.cancel().unwrap();
                assert!(job.resume(saved, false).is_err());
            }
            assert!(job.start(false).is_err());
            assert!(job.status.terminal());
        }
    }

    #[test]
    fn only_overlapping_releases_recoup_the_transfer() {
        assert_eq!(migration_gain(115_000, 53_000, 150_000, 300), 62_000);
        assert_eq!(migration_gain(115_000, 125_000, 150_000, 300), 0);
        assert_eq!(migration_gain(100, 0, 10, 30), 0);
    }
}
