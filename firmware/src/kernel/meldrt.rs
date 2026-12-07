//! MeldRT CPU and serial scheduling, from MeldRT commit 3c13342.
#![forbid(unsafe_code)]

#[derive(Clone, Copy)]
pub struct Job {
    pub cpu_us: u32,
    pub serial_us: u32,
    pub deadline_us: u32,
}

#[derive(Clone, Copy)]
pub struct BranchCost {
    pub cpu_us: u32,
    pub serial_us: u32,
}

#[derive(Clone, Copy)]
pub struct ReadyPair {
    pub report: Job,
    pub peer: Job,
    pub now_us: u32,
    pub serial_ready_us: u32,
    pub frame_us: u32,
    pub prefer_peer_on_tie: u32,
    pub observed_cpu_us: u32,
    pub report_invocations: u32,
    pub peer_invocations: u32,
    pub background_us: u32,
    pub reserve_margin_us: u32,
}

pub struct Transition {
    pub state: u32,
    pub event: u32,
    pub epoch: u32,
    pub request_epoch: u32,
    pub branch: u32,
    pub elapsed_us: u32,
    pub deadline_us: u32,
}

pub const FRAME_SLOTS: usize = 9;

#[derive(Clone, Copy)]
pub struct FrameSet {
    pub ready: u32,
    pub due_us: [u32; FRAME_SLOTS],
    pub ticket: [u32; FRAME_SLOTS],
}

pub struct WireCosts {
    pub now_us: u32,
    pub remaining_us: [u32; FRAME_SLOTS],
}

mod policy {
    #![forbid(unsafe_code)]

    use super::{BranchCost, FrameSet, Job, ReadyPair, Transition, WireCosts, FRAME_SLOTS};

    const MAX_WINDOW_US: u32 = 2_000_000;
    const MAX_INVOCATIONS: u32 = 8;

    pub fn reserve(now: u32, frame: u32, ready: u32, due: u32, service: u32, margin: u32) -> u32 {
        let latest_start = due.saturating_sub(service.saturating_add(margin));
        if margin != 0 && ready <= latest_start && now < latest_start
            && now.saturating_add(frame) > latest_start {
            latest_start - now
        } else {
            0
        }
    }

    pub fn foreground_gap(now: u32, frame: u32, ready: u32, due: u32, service: u32, margin: u32) -> u32 {
        let wait = ready.saturating_sub(now);
        let room = frame.saturating_sub(margin.saturating_mul(2));
        if wait > 0 && wait <= room / 3 && ready.saturating_add(service).saturating_add(margin) <= due {
            wait
        } else {
            0
        }
    }

    pub fn prefix_fits_queued_wire(queued: u32, prefix: u32, next_record: u32, margin: u32) -> bool {
        prefix != 0 && next_record != 0 && next_record <= prefix
            && queued <= MAX_WINDOW_US
            && prefix.saturating_add(next_record).saturating_add(margin) <= queued
    }

    pub fn foreground_start_gap(
        now: u32, frame: u32, ready: u32, due: u32, service: u32, margin: u32,
        until_next: u32, foreground_wire: u32,
    ) -> u32 {
        if until_next == 0 || foreground_wire.saturating_add(frame) < until_next
            || ready.saturating_add(service).saturating_add(margin) > due
        {
            return 0;
        }
        serial_hold(now, ready, frame.saturating_sub(margin))
    }

    pub fn first_ready_gap(
        now: u32, frame: u32, ready: u32, due: u32, service: u32, margin: u32,
        until_next: u32, foreground_wire: u32, queued_wire: u32, prefix: bool,
    ) -> u32 {
        // Publication releases the bus immediately. The timer is a bound on
        // waiting for a late prediction, rather than the predicted ready time.
        let timeout = ready.saturating_add(margin);
        let wait = serial_hold(now, timeout, frame.saturating_sub(margin));
        if wait == 0 || timeout.saturating_add(service) > due {
            return 0;
        }
        // Reserve against both report branches before the prefix reveals the result.
        // Any speculative idle time must fit along with all queued and foreground bytes.
        let fits = foreground_wire.saturating_add(queued_wire)
            .saturating_add(wait).saturating_add(margin) <= until_next;
        if until_next != 0 && (fits || (!prefix && foreground_wire.saturating_add(frame) >= until_next)) {
            wait
        } else {
            0
        }
    }

    pub fn reserve_across_batch(
        now: u32, frame: u32, ready: u32, due: u32, service: u32, margin: u32,
        queued_due: u32, queued_service: u32,
    ) -> u32 {
        if queued_due <= due
            || due.saturating_add(queued_service).saturating_add(margin) > queued_due
        {
            return 0;
        }
        reserve(now, frame, ready, due, service, margin)
    }

    fn serial_start(state: &ReadyPair, ready: u32, available: u32, background: u32, job: Job) -> (u32, u32) {
        let frame = state.frame_us;
        let occupied = if frame != 0 && background != 0 && ready > available {
            let before = (((ready - available) / frame) * frame).min(background);
            let boundary = available + before;
            let next = frame.min(background - before);
            if boundary < ready && reserve(boundary, next, ready, job.deadline_us,
                                            job.serial_us, state.reserve_margin_us) != 0 {
                before
            } else {
                ((ready - available).div_ceil(frame) * frame).min(background)
            }
        } else {
            0
        };
        (ready.max(available + occupied), background - occupied)
    }

    // A running foreground or background frame cannot be interrupted.
    fn finish(state: &ReadyPair, first: Job, second: Job) -> (u32, u32) {
        let first_cpu = state.now_us + first.cpu_us;
        let second_cpu = first_cpu + second.cpu_us;
        let (first_wire, background) = serial_start(state, first_cpu, state.serial_ready_us,
                                                    state.background_us, first);
        let first_end = first_wire + first.serial_us;
        if state.frame_us > 0 && second.deadline_us < first.deadline_us && second_cpu < first_end {
            let wait = second_cpu.saturating_sub(first_wire);
            let before = first_wire + wait / state.frame_us * state.frame_us;
            let next = state.frame_us.min(first_end - before);
            if before < second_cpu && reserve(before, next, second_cpu, second.deadline_us,
                                               second.serial_us, state.reserve_margin_us) != 0 {
                return (first_end + second.serial_us + second_cpu - before, second_cpu + second.serial_us);
            }
            let boundary = (first_wire + wait.div_ceil(state.frame_us) * state.frame_us).min(first_end);
            let second_end = boundary + second.serial_us;
            if boundary < first_end {
                return (first_end + second.serial_us, second_end);
            }
        }
        let (second_wire, _) = serial_start(state, second_cpu, first_end, background, second);
        let second_end = second_wire + second.serial_us;
        (first_end, second_end)
    }

    struct WireProjection {
        at: u32,
        ready: [u32; 3],
        done: [u32; 3],
        frame: u32,
        second_due_first: bool,
    }

    impl WireProjection {
        fn drain<const ROLE: usize>(&mut self, until: u32) {
            if self.at >= until || self.ready[ROLE] == 0 {
                return;
            }
            // Account for a frame already started when the next result arrives.
            let span = until - self.at;
            let slots = 1 + (span - 1).checked_div(self.frame).unwrap_or(0);
            let served = self.ready[ROLE].min(slots.saturating_mul(self.frame));
            self.at += served;
            self.ready[ROLE] -= served;
            if self.ready[ROLE] == 0 {
                self.done[ROLE] = self.at;
            }
        }

        fn drain_before(&mut self, until: u32) {
            if self.second_due_first {
                self.drain::<1>(until);
                self.drain::<0>(until);
            } else {
                self.drain::<0>(until);
                self.drain::<1>(until);
            }
            self.drain::<2>(until);
            self.at = self.at.max(until);
        }

        fn publish<const ROLE: usize>(&mut self, cpu: u32, job: Job, count: u32) -> u32 {
            let count = count.max(1);
            let mut published = 0;
            for record in 1..=count {
                self.drain_before(cpu + (job.cpu_us * record).div_ceil(count));
                let produced = job.serial_us * record / count;
                self.ready[ROLE] += produced - published;
                published = produced;
            }
            cpu + job.cpu_us
        }
    }

    fn finish_incremental(
        state: &ReadyPair, jobs: [Job; 2], counts: [u32; 2], prefixes: [u32; 2],
    ) -> (u32, u32) {
        let [first, second] = jobs;
        let [first_count, second_count] = counts;
        let mut wire = WireProjection {
            at: state.serial_ready_us.max(state.now_us),
            ready: [0, 0, state.background_us],
            done: [0; 3],
            frame: state.frame_us,
            second_due_first: second.deadline_us < first.deadline_us,
        };
        let first_end = wire.publish::<0>(state.now_us + prefixes[0], first, first_count);
        let second_end = wire.publish::<1>(first_end + prefixes[1], second, second_count);
        wire.drain_before(u32::MAX);
        (wire.done[0].max(first_end), wire.done[1].max(second_end))
    }

    fn loss(first: Job, second: Job, done: (u32, u32)) -> (u8, u32, u32) {
        let first_late = done.0.saturating_sub(first.deadline_us);
        let second_late = done.1.saturating_sub(second.deadline_us);
        (
            u8::from(first_late != 0) + u8::from(second_late != 0),
            first_late + second_late,
            done.0.max(done.1),
        )
    }

    fn valid(job: Job) -> bool {
        job.deadline_us != 0
            && job.deadline_us <= MAX_WINDOW_US
            && job.cpu_us <= job.deadline_us
            && job.serial_us <= job.deadline_us
    }

    fn valid_pair(state: &ReadyPair) -> bool {
        valid(state.report)
            && valid(state.peer)
            && state.now_us < state.report.deadline_us.max(state.peer.deadline_us)
            && state.serial_ready_us <= MAX_WINDOW_US
            && state.frame_us <= MAX_WINDOW_US
            && state.prefer_peer_on_tie <= 1
            && state.observed_cpu_us <= state.now_us
            && state.report_invocations <= MAX_INVOCATIONS
            && state.peer_invocations <= MAX_INVOCATIONS
            && state.background_us <= MAX_WINDOW_US
            && state.reserve_margin_us <= state.frame_us
    }

    pub fn early_peer(state: &ReadyPair, prefix_left_us: u32) -> bool {
        if !valid_pair(state) || prefix_left_us == 0 || prefix_left_us > state.report.cpu_us
            || state.peer.deadline_us >= state.report.deadline_us {
            return false;
        }
        let ready_after_prefix = state.now_us + prefix_left_us + state.peer.cpu_us;
        let (wire_after_prefix, _) = serial_start(
            state, ready_after_prefix, state.serial_ready_us, state.background_us, state.peer);
        if wire_after_prefix + state.peer.serial_us <= state.peer.deadline_us {
            return false;
        }
        let done = finish(state, state.peer, state.report);
        done.0 <= state.peer.deadline_us && done.1 <= state.report.deadline_us
    }

    pub fn branch_lookahead(
        state: &ReadyPair, prefix_left_us: u32, branches: [BranchCost; 2],
    ) -> bool {
        if !valid_pair(state) || prefix_left_us == 0 || prefix_left_us > state.report.cpu_us {
            return false;
        }
        let after_prefix = ReadyPair { now_us: state.now_us + prefix_left_us, ..*state };
        let mut improves = false;
        for branch in branches {
            let tail = Job {
                cpu_us: branch.cpu_us,
                serial_us: branch.serial_us,
                deadline_us: state.report.deadline_us,
            };
            if !valid(tail) || tail.cpu_us > state.report.cpu_us - prefix_left_us
                || tail.serial_us > state.report.serial_us
            {
                return false;
            }
            let report = Job { cpu_us: tail.cpu_us + prefix_left_us, ..tail };
            let immediate = loss(state.peer, report, finish(state, state.peer, report));
            let delayed = loss(tail, state.peer, finish(&after_prefix, tail, state.peer))
                .min(loss(state.peer, tail, finish(&after_prefix, state.peer, tail)));
            if immediate.0 != 0 || immediate > delayed {
                return false;
            }
            improves |= immediate < delayed;
        }
        improves
    }

    pub fn incremental_branch_lookahead(
        state: &ReadyPair, prefix: u32, branches: [BranchCost; 2], calls: [u32; 2], allow_overload: bool,
    ) -> bool {
        if !valid_pair(state) || state.frame_us == 0 || prefix == 0 || prefix > state.report.cpu_us
            || state.peer.deadline_us >= state.report.deadline_us {
            return false;
        }
        let peer = state.peer;
        let mut improves = false;
        for (branch, count) in branches.into_iter().zip(calls) {
            let report = Job { cpu_us: branch.cpu_us, serial_us: branch.serial_us, ..state.report };
            if !valid(report) || count > MAX_INVOCATIONS || report.cpu_us > state.report.cpu_us - prefix
                || report.serial_us > state.report.serial_us {
                return false;
            }
            let peer_counts = [state.peer_invocations, count];
            let now = loss(peer, report, finish_incremental(state, [peer, report], peer_counts, [0, prefix]));
            let later_peer = loss(peer, report,
                finish_incremental(state, [peer, report], peer_counts, [prefix, 0]));
            let later_report = loss(report, peer,
                finish_incremental(state, [report, peer], [count, state.peer_invocations], [prefix, 0]));
            let later = later_peer.min(later_report);
            if now > later || (now.0 != 0 && !allow_overload) {
                return false;
            }
            improves |= now < later;
        }
        improves
    }

    pub fn checkpoint(state: &ReadyPair, release_us: u32, compare_completion: bool) -> bool {
        if !valid_pair(state) || release_us > state.now_us || state.report.cpu_us == 0 {
            return false;
        }
        let peer_first = finish(state, state.peer, state.report);
        let report_first = finish(state, state.report, state.peer);
        peer_first.0 <= state.peer.deadline_us && peer_first.1 <= state.report.deadline_us
            && (report_first.1 > state.peer.deadline_us
                || (compare_completion && peer_first.0.max(peer_first.1) < report_first.0.max(report_first.1)))
    }

    pub fn reserve_checkpoint(state: &ReadyPair, release_us: u32, invocation_us: u32) -> bool {
        if !valid_pair(state) || invocation_us == 0 || invocation_us > state.report.cpu_us
            || release_us <= state.now_us || release_us >= state.now_us + invocation_us
        {
            return false;
        }
        let hold = ReadyPair { now_us: release_us, ..*state };
        let both = finish(&hold, state.peer, state.report);
        if both.0 > state.peer.deadline_us || both.1 > state.report.deadline_us {
            return false;
        }
        let next = ReadyPair {
            now_us: state.now_us + invocation_us,
            report: Job { cpu_us: state.report.cpu_us - invocation_us, ..state.report },
            ..*state
        };
        loss(next.report, next.peer, finish(&next, next.report, next.peer)).0 != 0
            && (next.report.cpu_us == 0
                || loss(next.peer, next.report, finish(&next, next.peer, next.report)).0 != 0)
    }

    pub fn choose(state: &ReadyPair, incremental: bool) -> Option<bool> {
        if !valid_pair(state) || (incremental && state.frame_us == 0) {
            return None;
        }
        let (mut a, mut b) = (state.report, state.peer);
        if state.observed_cpu_us != 0 {
            a.cpu_us = a.cpu_us.min(state.observed_cpu_us * state.report_invocations.max(1));
            b.cpu_us = b.cpu_us.min(state.observed_cpu_us * state.peer_invocations.max(1));
        }
        let (report_first, peer_first) = if incremental {
            let (report, peer) = (state.report_invocations, state.peer_invocations);
            (finish_incremental(state, [a, b], [report, peer], [0, 0]),
             finish_incremental(state, [b, a], [peer, report], [0, 0]))
        } else {
            (finish(state, a, b), finish(state, b, a))
        };
        let report_first = loss(a, b, report_first);
        let peer_first = loss(b, a, peer_first);
        Some(peer_first < report_first || (peer_first == report_first && state.prefer_peer_on_tie == 1))
    }

    pub fn report_progress(state: &ReadyPair, completed: u32, invocation_us: u32) -> Option<bool> {
        let total = state.report_invocations;
        if !valid_pair(state) || completed == 0 || completed >= total || invocation_us == 0
            || invocation_us > state.now_us || state.peer_invocations == 0
        {
            return None;
        }
        let remaining = total - completed;
        let pair = ReadyPair {
            report: Job {
                cpu_us: (state.report.cpu_us * remaining).div_ceil(total),
                serial_us: (state.report.serial_us * remaining).div_ceil(total),
                ..state.report
            },
            observed_cpu_us: invocation_us,
            report_invocations: remaining,
            prefer_peer_on_tie: 0,
            ..*state
        };
        choose(&pair, true)
    }

    #[derive(Clone, Copy)]
    pub enum ReleaseOrder {
        Checkpoint = 0,
        Peer = 1,
        Report = 2,
    }

    pub fn before_checkpoint(state: &ReadyPair, completed: u32, expected_us: u32) -> Option<ReleaseOrder> {
        use ReleaseOrder::{Checkpoint, Peer, Report};
        let total = state.report_invocations;
        let sample = state.observed_cpu_us;
        if !valid_pair(state) || completed >= total || state.peer_invocations == 0
            || state.frame_us == 0 || sample == 0 || expected_us > MAX_WINDOW_US
        {
            return None;
        }
        let left = total - completed;
        let active = expected_us.saturating_sub(state.now_us).max(state.reserve_margin_us).min(sample);
        let record_us = state.report.serial_us.div_ceil(total);
        let remaining = Job {
            cpu_us: sample * (left - 1),
            serial_us: (state.report.serial_us * left).div_ceil(total) - record_us,
            ..state.report
        };
        let peer = Job { cpu_us: state.peer.cpu_us.min(sample * state.peer_invocations), ..state.peer };
        let project = |order| {
            let mut wire = WireProjection {
                at: state.serial_ready_us.max(state.now_us),
                ready: [0, 0, state.background_us],
                done: [0; 3],
                frame: state.frame_us,
                second_due_first: peer.deadline_us < remaining.deadline_us,
            };
            let report_at = if matches!(order, Peer) {
                wire.publish::<1>(state.now_us, peer, state.peer_invocations) + active
            } else {
                state.now_us + active
            };
            wire.drain_before(report_at);
            wire.ready[0] += record_us;
            let resume = if matches!(order, Checkpoint) {
                wire.publish::<1>(report_at, peer, state.peer_invocations)
            } else {
                report_at
            };
            let report_end = if left > 1 {
                wire.publish::<0>(resume, remaining, left - 1)
            } else {
                resume
            };
            if matches!(order, Report) {
                wire.publish::<1>(report_end, peer, state.peer_invocations);
            }
            wire.drain_before(u32::MAX);
            loss(remaining, peer, (wire.done[0], wire.done[1]))
        };
        let immediate = project(Peer);
        let checkpoint = project(Checkpoint);
        // A raw latency estimate close to the timer granularity is a tie.
        let choose_peer = (immediate.0, immediate.1, immediate.2.saturating_add(state.reserve_margin_us)) < checkpoint;
        if state.report.deadline_us <= peer.deadline_us && left > 1 {
            let keep_report = project(Report);
            let competing = if choose_peer { immediate } else { checkpoint };
            if keep_report.0 <= competing.0 && keep_report.1 <= competing.1
                && keep_report.2.saturating_add(state.reserve_margin_us) < competing.2
            {
                return Some(Report);
            }
        }
        Some(if choose_peer { Peer } else { Checkpoint })
    }

    pub fn transition(req: Transition) -> i32 {
        if req.epoch == 0 || req.request_epoch != req.epoch || req.state > 3 {
            return -1;
        }
        match (req.event, req.state) {
            (0, _) if req.branch >= 2 => -1,
            (0, _) if req.elapsed_us >= req.deadline_us => -2,
            (0, 0) => 1, // publish runtime evidence
            (1, 1) => 2, // begin the released continuation
            (2, 2) => 3, // transfer output to the trusted driver
            (0, _) | (1, 2..=3) | (2, 3) => -3,
            _ => -1,
        }
    }

    pub fn serial_frame(pending: u32, report_due: u32, peer_due: u32) -> i32 {
        match pending {
            1 | 5 => 0,
            2 | 6 => 1,
            3 | 7 => i32::from(peer_due < report_due),
            4 => 2,
            _ => -1,
        }
    }

    pub fn serial_stream(frames: &FrameSet, mut ready: u32) -> Option<usize> {
        if ready >> FRAME_SLOTS != 0 {
            return None;
        }
        let mut best = None;
        while ready != 0 {
            let slot = ready.trailing_zeros() as usize;
            let key = (*frames.due_us.get(slot)?, *frames.ticket.get(slot)?);
            if best.is_none_or(|(current, _)| key < current) {
                best = Some((key, slot));
            }
            ready &= ready - 1;
        }
        best.map(|(_, index)| index)
    }

    fn feasible_frames(frames: &FrameSet, costs: &WireCosts) -> Option<u32> {
        if frames.ready >> FRAME_SLOTS != 0 {
            return None;
        }
        let mut remaining = frames.ready;
        let mut feasible = 0;
        while remaining != 0 {
            let slot = remaining.trailing_zeros() as usize;
            let deadline = *frames.due_us.get(slot)?;
            let service = *costs.remaining_us.get(slot)?;
            if deadline != u32::MAX && service != 0
                && deadline.checked_sub(costs.now_us).is_some_and(|slack| service <= slack)
            {
                feasible |= 1 << slot;
            }
            remaining &= remaining - 1;
        }
        Some(feasible)
    }

    pub fn feasible_stream(frames: &FrameSet, costs: &WireCosts) -> Option<usize> {
        let feasible = feasible_frames(frames, costs)?;
        // Only defer a packet when an on-time alternative is ready. The
        // unfiltered queue still drains when no foreground packet can meet its due time.
        let ready = if feasible == 0 { frames.ready } else { feasible };
        serial_stream(frames, ready)
    }

    pub fn slack_stream(frames: &FrameSet, costs: &WireCosts, finishable: u32, guard: u32) -> Option<usize> {
        let feasible = feasible_frames(frames, costs)?;
        let fallback = serial_stream(frames, if feasible == 0 { frames.ready } else { feasible });
        let mut ready = feasible;
        let mut finish = costs.now_us;
        let mut shortest = None;
        while let Some(slot) = serial_stream(frames, ready) {
            let service = *costs.remaining_us.get(slot)?;
            finish = finish.saturating_add(service);
            if finish.saturating_add(guard) > *frames.due_us.get(slot)? {
                return fallback;
            }
            // Foreground slots occur in report/peer pairs separated by background slots.
            if finishable & (1 << slot) != 0 && slot % 3 < 2 {
                let sibling = if slot % 3 == 0 { slot + 1 } else { slot - 1 };
                let pair = service.saturating_add(*costs.remaining_us.get(sibling)?);
                if shortest.is_none_or(|(best, _)| pair < best) {
                    shortest = Some((pair, slot));
                }
            }
            ready &= !(1 << slot);
        }
        shortest.map(|(_, slot)| slot).or(fallback)
    }

    pub fn record_stream(frames: &FrameSet, costs: &WireCosts, guard: u32) -> Option<(usize, bool)> {
        let feasible = feasible_frames(frames, costs)?;
        let regular = serial_stream(frames, if feasible == 0 { frames.ready } else { feasible })?;
        if feasible.count_ones() < 2 || guard == 0 {
            return Some((regular, false));
        }
        let shortest = costs.remaining_us.iter().enumerate()
            .filter(|(slot, _)| feasible & (1 << slot) != 0)
            .min_by_key(|&(slot, cost)| (cost, frames.due_us.get(slot), frames.ticket.get(slot)))?.0;
        if shortest == regular {
            return Some((regular, false));
        }

        // Charge one extra frame against every admitted foreground deadline.
        // Pending streams still count while their next results are unavailable.
        let mut admitted = 0;
        for (slot, (&service, &due)) in costs.remaining_us.iter().zip(&frames.due_us).enumerate() {
            if service != 0 && due != u32::MAX {
                admitted |= 1 << slot;
            }
        }
        let mut finish = costs.now_us.saturating_add(guard);
        while let Some(slot) = serial_stream(frames, admitted) {
            finish = finish.saturating_add(*costs.remaining_us.get(slot)?);
            if finish > *frames.due_us.get(slot)? {
                return Some((regular, false));
            }
            admitted &= !(1 << slot);
        }
        Some((shortest, true))
    }

    pub fn serial_hold(now: u32, ready: u32, frame: u32) -> u32 {
        let until_ready = ready.saturating_sub(now);
        if until_ready < frame { until_ready } else { 0 }
    }

    pub fn serial_burst_count(
        complete_frames: u32, frame_us: u32, until_release_us: u32, selected_due: u32, unseen_due: u32,
    ) -> u32 {
        if unseen_due != u32::MAX && unseen_due <= selected_due {
            return 1;
        }
        until_release_us.checked_div(frame_us).unwrap_or(0).min(complete_frames).min(4).max(1)
    }

    pub fn fit_serial_frame(bytes: u32, frames: u32, available_us: u32) -> u32 {
        const MIN_FRAME: u32 = 16;
        const MAX_FRAME: u32 = 192;
        if frames == 0 || frames > 512 || bytes < frames * MIN_FRAME || bytes > frames * MAX_FRAME {
            return 0;
        }
        let following = frames - 1;
        let minimum = MIN_FRAME.max(bytes.saturating_sub(following * MAX_FRAME));
        let maximum = MAX_FRAME.min(bytes - following * MIN_FRAME);
        let fitted = maximum.min(available_us.saturating_mul(1152) / 100_000);
        if fitted >= minimum { fitted } else { 0 }
    }
}

pub fn meldrt_joint_choose(snapshot: ReadyPair) -> i32 {
    match policy::choose(&snapshot, false) {
        Some(false) => 0,
        Some(true) => 1,
        None => -1,
    }
}

pub fn meldrt_joint_prefix_fits_queued_wire(queued: u32, prefix: u32, next_record: u32, margin: u32) -> bool {
    policy::prefix_fits_queued_wire(queued, prefix, next_record, margin)
}

pub fn meldrt_joint_choose_incremental(snapshot: ReadyPair) -> i32 {
    policy::choose(&snapshot, true).map_or(-1, i32::from)
}

pub fn meldrt_joint_report_progress_order(
    snapshot: ReadyPair, completed: u32, invocation_us: u32,
) -> i32 {
    policy::report_progress(&snapshot, completed, invocation_us).map_or(-1, i32::from)
}

pub fn meldrt_joint_peer_release_order(snapshot: ReadyPair, completed: u32, expected_us: u32) -> i32 {
    policy::before_checkpoint(&snapshot, completed, expected_us).map_or(-1, |order| order as i32)
}

pub fn meldrt_joint_early_peer(snapshot: ReadyPair, prefix_left_us: u32) -> i32 {
    i32::from(policy::early_peer(&snapshot, prefix_left_us))
}

pub fn meldrt_joint_branch_lookahead(
    snapshot: ReadyPair, prefix_left_us: u32, short: BranchCost, long: BranchCost,
) -> i32 {
    i32::from(policy::branch_lookahead(&snapshot, prefix_left_us, [short, long]))
}

pub fn meldrt_joint_incremental_branch_lookahead(
    snapshot: ReadyPair, prefix_left_us: u32, short: BranchCost, long: BranchCost,
    short_calls: u32, long_calls: u32,
) -> i32 {
    i32::from(policy::incremental_branch_lookahead(
        &snapshot, prefix_left_us, [short, long], [short_calls, long_calls], false,
    ))
}

pub fn meldrt_joint_incremental_overload_lookahead(
    snapshot: ReadyPair, prefix_left_us: u32, short: BranchCost, long: BranchCost,
    short_calls: u32, long_calls: u32,
) -> i32 {
    i32::from(policy::incremental_branch_lookahead(
        &snapshot, prefix_left_us, [short, long], [short_calls, long_calls], true,
    ))
}

pub fn meldrt_joint_checkpoint_pair(snapshot: ReadyPair, release_us: u32) -> i32 {
    i32::from(policy::checkpoint(&snapshot, release_us, false))
}

pub fn meldrt_joint_released_checkpoint_pair(snapshot: ReadyPair, release_us: u32) -> i32 {
    i32::from(policy::checkpoint(&snapshot, release_us, true))
}

pub fn meldrt_joint_reserve_checkpoint_pair(snapshot: ReadyPair, release_us: u32,
                                                       invocation_us: u32) -> i32 {
    i32::from(policy::reserve_checkpoint(&snapshot, release_us, invocation_us))
}

pub fn meldrt_joint_transition(request: Transition) -> i32 {
    policy::transition(request)
}

pub fn meldrt_joint_serial_frame(pending: u32, report_due: u32, peer_due: u32) -> i32 {
    policy::serial_frame(pending, report_due, peer_due)
}

pub fn meldrt_joint_serial_stream(frames: FrameSet) -> i32 {
    policy::serial_stream(&frames, frames.ready).map_or(-1, |index| index as i32)
}

pub fn meldrt_joint_feasible_stream(frames: FrameSet, costs: WireCosts) -> i32 {
    policy::feasible_stream(&frames, &costs).map_or(-1, |index| index as i32)
}

pub fn meldrt_joint_slack_stream(frames: FrameSet, costs: WireCosts, finishable: u32, guard: u32) -> i32 {
    policy::slack_stream(&frames, &costs, finishable, guard).map_or(-1, |index| index as i32)
}

pub fn meldrt_joint_record_stream(frames: FrameSet, costs: WireCosts, guard: u32) -> i32 {
    policy::record_stream(&frames, &costs, guard)
        .map_or(-1, |(slot, single_frame)| (slot + usize::from(single_frame) * FRAME_SLOTS) as i32)
}

pub fn meldrt_joint_serial_hold(now: u32, ready: u32, frame: u32) -> u32 {
    policy::serial_hold(now, ready, frame)
}

pub fn meldrt_joint_serial_burst_count(
    complete_frames: u32, frame_us: u32, until_release_us: u32, selected_due: u32, unseen_due: u32,
) -> u32 {
    policy::serial_burst_count(complete_frames, frame_us, until_release_us, selected_due, unseen_due)
}

pub fn meldrt_joint_fit_serial_frame(bytes: u32, frames: u32, available_us: u32) -> u32 {
    policy::fit_serial_frame(bytes, frames, available_us)
}

pub fn meldrt_joint_serial_reserve(
    now: u32, frame: u32, ready: u32, due: u32, service: u32, margin: u32,
) -> u32 {
    policy::reserve(now, frame, ready, due, service, margin)
}

pub fn meldrt_joint_foreground_gap(
    now: u32, frame: u32, ready: u32, due: u32, service: u32, margin: u32,
) -> u32 {
    policy::foreground_gap(now, frame, ready, due, service, margin)
}

pub fn meldrt_joint_foreground_start_gap(
    now: u32, frame: u32, ready: u32, due: u32, service: u32, margin: u32,
    until_next: u32, foreground_wire: u32,
) -> u32 {
    policy::foreground_start_gap(now, frame, ready, due, service, margin, until_next, foreground_wire)
}

pub fn meldrt_joint_first_ready_gap(
    now: u32, frame: u32, ready: u32, due: u32, service: u32, margin: u32,
    until_next: u32, foreground_wire: u32, queued_wire: u32, prefix: u32,
) -> u32 {
    policy::first_ready_gap(now, frame, ready, due, service, margin, until_next,
                            foreground_wire, queued_wire, prefix != 0)
}

pub fn meldrt_joint_serial_reserve_across_batch(
    now: u32, frame: u32, ready: u32, due: u32, service: u32, margin: u32,
    queued_due: u32, queued_service: u32,
) -> u32 {
    policy::reserve_across_batch(now, frame, ready, due, service, margin, queued_due, queued_service)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_released_successor_can_shorten_completion_with_both_deadlines_met() {
        let mut state = workload(60_000, 10_000, 100_000);
        state.now_us = 100_000;
        state.report = Job { cpu_us: 60_000, serial_us: 10_000, deadline_us: 300_000 };
        state.peer = Job { cpu_us: 20_000, serial_us: 50_000, deadline_us: 250_000 };
        assert!(!policy::checkpoint(&state, 100_000, false));
        assert!(policy::checkpoint(&state, 100_000, true));
        assert!(!policy::checkpoint(&state, 100_001, true));
        state.report.deadline_us = 185_000;
        assert!(!policy::checkpoint(&state, 100_000, true));
    }

    #[test]
    fn partial_serial_frame_preserves_byte_and_frame_budgets() {
        assert_eq!(policy::fit_serial_frame(217, 2, 8000), 92);
        assert_eq!(policy::fit_serial_frame(217, 2, 2000), 0);
        assert_eq!(policy::fit_serial_frame(384, 2, 16000), 0);
        assert_eq!(policy::fit_serial_frame(217, 0, 8000), 0);
    }

    fn workload(report_cpu: u32, report_serial: u32, busy_until: u32) -> ReadyPair {
        ReadyPair {
            report: Job {
                cpu_us: report_cpu,
                serial_us: report_serial,
                deadline_us: 510_000,
            },
            peer: Job {
                cpu_us: 190_000,
                serial_us: 10_000,
                deadline_us: 475_000,
            },
            now_us: 0,
            serial_ready_us: busy_until,
            frame_us: 0,
            prefer_peer_on_tie: 0,
            observed_cpu_us: 0,
            report_invocations: 0,
            peer_invocations: 0,
            background_us: 0,
            reserve_margin_us: 0,
        }
    }

    #[test]
    fn different_orders_keep_both_deadlines_under_different_engine_and_link_state() {
        // These are synthetic job costs for the two-resource planner.
        assert_eq!(meldrt_joint_choose(workload(20_000, 180_000, 0)), 0);
        assert_eq!(meldrt_joint_choose(workload(20_000, 180_000, 300_000)), 1);
        assert_eq!(meldrt_joint_choose(workload(190_000, 150_000, 300_000)), 0);
    }

    #[test]
    fn releasing_middle_results_changes_the_best_cpu_order() {
        let mut state = workload(120_000, 120_000, 0);
        state.report.deadline_us = 210_000;
        state.peer = Job { cpu_us: 40_000, serial_us: 40_000, deadline_us: 260_000 };
        state.frame_us = 20_000;
        state.report_invocations = 2;
        state.peer_invocations = 1;
        assert_eq!(meldrt_joint_choose(state), 1);
        assert_eq!(meldrt_joint_choose_incremental(state), 0);
        state.report_invocations = 8;
        assert!(policy::choose(&state, true).is_some());
        state.report_invocations = 9;
        assert_eq!(meldrt_joint_choose_incremental(state), -1);
    }

    #[test]
    fn early_records_can_help_before_the_report_branch_is_known() {
        let mut state = workload(60_000, 10_000, 0);
        state.peer = Job { cpu_us: 80_000, serial_us: 60_000, deadline_us: 240_000 };
        state.frame_us = 10_000;
        state.peer_invocations = 2;
        let short = BranchCost { cpu_us: 0, serial_us: 5_000 };
        let long = BranchCost { cpu_us: 40_000, serial_us: 10_000 };
        assert_eq!(meldrt_joint_early_peer(state, 20_000), 0);
        assert_eq!(meldrt_joint_incremental_branch_lookahead(state, 20_000, short, long, 0, 1), 1);
        assert_eq!(meldrt_joint_incremental_branch_lookahead(state, 20_000, short, long, 0, 9), 0);
    }

    #[test]
    fn overload_lookahead_protects_a_feasible_branch_without_adding_misses_to_the_long_branch() {
        let state = ReadyPair {
            report: Job { cpu_us: 691_000, serial_us: 800_000, deadline_us: 1_551_000 },
            peer: Job { cpu_us: 632_000, serial_us: 533_334, deadline_us: 751_000 },
            now_us: 20_000,
            serial_ready_us: 20_000,
            frame_us: 16_667,
            observed_cpu_us: 0,
            report_invocations: 0,
            peer_invocations: 8,
            prefer_peer_on_tie: 0,
            background_us: 0,
            reserve_margin_us: 2_000,
        };
        let short = BranchCost { cpu_us: 0, serial_us: 16_667 };
        let long = BranchCost { cpu_us: 632_000, serial_us: 800_000 };
        assert_eq!(meldrt_joint_incremental_branch_lookahead(state, 59_000, short, long, 0, 8), 0);
        assert_eq!(meldrt_joint_incremental_overload_lookahead(state, 59_000, short, long, 0, 8), 1);
    }

    #[test]
    fn holds_the_current_order_on_a_tie_and_rejects_invalid_horizons() {
        let mut state = workload(20_000, 180_000, 0);
        state.peer = state.report;
        state.prefer_peer_on_tie = 1;
        assert_eq!(meldrt_joint_choose(state), 1);
        let mut state = workload(20_000, 180_000, 0);
        state.now_us = u32::MAX;
        assert_eq!(meldrt_joint_choose(state), -1);
        assert_eq!(meldrt_joint_choose(workload(u32::MAX, 0, 0)), -1);
    }

    #[test]
    fn prebranch_overlap_must_help_without_risking_either_output() {
        let mut state = workload(60, 35, 0);
        state.report.deadline_us = 200;
        state.peer = Job { cpu_us: 30, serial_us: 80, deadline_us: 200 };
        let branches = [BranchCost { cpu_us: 0, serial_us: 10 }, BranchCost { cpu_us: 40, serial_us: 35 }];
        assert!(policy::branch_lookahead(&state, 20, branches));
        state.report.deadline_us = 130;
        assert!(!policy::branch_lookahead(&state, 20, branches));
    }

    #[test]
    fn serial_resumes_background_when_the_urgent_frames_are_drained() {
        assert_eq!(meldrt_joint_serial_frame(4, 20, 10), 2);
        assert_eq!(meldrt_joint_serial_frame(5, 20, 10), 0);
        assert_eq!(meldrt_joint_serial_frame(7, 20, 10), 1);
        assert_eq!(meldrt_joint_serial_frame(7, 10, 20), 0);
        assert_eq!(meldrt_joint_serial_frame(8, 10, 20), -1);
    }

    #[test]
    fn prioritizes_foreground_that_can_still_finish_and_drains_otherwise() {
        let mut frames = FrameSet {
            ready: 7,
            due_us: [40, 50, u32::MAX, 0, 0, 0, 0, 0, 0],
            ticket: [0; FRAME_SLOTS],
        };
        let costs = |now_us| WireCosts { now_us, remaining_us: [25, 20, 1, 0, 0, 0, 0, 0, 0] };
        assert_eq!(policy::feasible_stream(&frames, &costs(15)), Some(0));
        assert_eq!(policy::feasible_stream(&frames, &costs(30)), Some(1));
        assert_eq!(policy::feasible_stream(&frames, &costs(31)), Some(0));
        frames.ready = 4;
        assert_eq!(policy::feasible_stream(&frames, &costs(31)), Some(2));
        frames.ready = 1 << FRAME_SLOTS;
        assert_eq!(policy::feasible_stream(&frames, &costs(31)), None);
    }

    #[test]
    fn report_prefix_fits_only_if_the_next_alarm_record_can_still_keep_the_wire_busy() {
        assert!(policy::prefix_fits_queued_wire(120_000, 55_000, 53_000, 2_000));
        assert!(!policy::prefix_fits_queued_wire(109_999, 55_000, 53_000, 2_000));
        assert!(!policy::prefix_fits_queued_wire(150_000, 55_000, 70_000, 2_000));
        assert!(!policy::prefix_fits_queued_wire(u32::MAX, 55_000, 53_000, 2_000));
    }

    #[test]
    fn spends_one_frame_of_slack_to_finish_a_short_pair() {
        let frames = FrameSet {
            ready: (1 << 1) | (1 << 3),
            due_us: [0, 320_000, 0, 350_000, 0, 0, 0, 0, 0],
            ticket: [0; FRAME_SLOTS],
        };
        let mut costs = WireCosts { now_us: 0, remaining_us: [0, 300_000, 0, 10_000, 0, 0, 0, 0, 0] };
        assert_eq!(policy::slack_stream(&frames, &costs, 1 << 3, 9000), Some(3));
        costs.now_us = 15_000;
        assert_eq!(policy::slack_stream(&frames, &costs, 1 << 3, 9000), Some(1));
    }

    #[test]
    fn short_result_can_borrow_only_if_partial_streams_keep_their_wire_budget() {
        let mut frames = FrameSet {
            ready: (1 << 1) | (1 << 3) | (1 << 5),
            due_us: [0, 320_000, 0, 350_000, 0, u32::MAX, 0, 0, 0],
            ticket: [0; FRAME_SLOTS],
        };
        let mut costs = WireCosts { now_us: 0, remaining_us: [0, 300_000, 0, 10_000, 0, 0, 0, 0, 0] };
        assert_eq!(policy::record_stream(&frames, &costs, 9_000), Some((3, true)));
        assert_eq!(policy::record_stream(&frames, &costs, 0), Some((1, false)));
        costs.now_us = 12_000;
        assert_eq!(policy::record_stream(&frames, &costs, 9_000), Some((1, false)));
        costs.now_us = 0;
        frames.due_us[6] = 340_000;
        costs.remaining_us[6] = 40_000;
        assert_eq!(policy::record_stream(&frames, &costs, 9_000), Some((1, false)));
        frames.ready = 1 << FRAME_SLOTS;
        assert_eq!(policy::record_stream(&frames, &costs, 9_000), None);
    }

    #[test]
    fn checkpoint_only_switches_after_release_when_both_can_finish() {
        let mut state = workload(23_000, 75_000, 0);
        state.now_us = 139_000;
        state.serial_ready_us = state.now_us;
        state.frame_us = 16_667;
        state.report.deadline_us = 375_001;
        state.peer = Job { cpu_us: 93_000, serial_us: 33_334, deadline_us: 268_500 };
        assert!(policy::checkpoint(&state, 131_000, false));
        assert!(!policy::checkpoint(&state, 140_000, false));
        state.report.deadline_us = 300_000;
        assert!(!policy::checkpoint(&state, 131_000, false));
        state.report.deadline_us = 375_001;
        state.peer.deadline_us = 300_000;
        assert!(!policy::checkpoint(&state, 131_000, false));
    }

    #[test]
    fn reserve_before_release_when_the_next_invocation_would_block_it() {
        let mut state = workload(23_200, 46_200, 0);
        state.now_us = 94_000;
        state.serial_ready_us = state.now_us;
        state.frame_us = 16_667;
        state.report = Job { cpu_us: 23_200, serial_us: 50_000, deadline_us: 241_668 };
        state.peer = Job { cpu_us: 46_200, serial_us: 16_668, deadline_us: 182_833 };
        assert!(policy::reserve_checkpoint(&state, 112_000, 23_200));
        assert!(!policy::reserve_checkpoint(&state, 117_200, 23_200));
        assert!(!policy::reserve_checkpoint(&state, 94_000, 23_200));
        assert!(!policy::reserve_checkpoint(&state, 112_000, 23_201));
        state.report.deadline_us = 210_000;
        assert!(!policy::reserve_checkpoint(&state, 112_000, 23_200));
    }

    #[test]
    fn previous_batch_yields_a_frame_only_with_both_deadlines_covered() {
        let delay = |queued_due, queued_service| {
            policy::reserve_across_batch(145_000, 16_667, 157_000, 210_166, 50_000, 2_000,
                                         queued_due, queued_service)
        };
        assert_eq!(delay(324_334, 50_000), 13_166);
        assert_eq!(delay(262_165, 50_000), 0);
        assert_eq!(delay(200_000, 1_000), 0);
    }

    #[test]
    fn stream_arbitration_uses_absolute_deadlines_and_oldest_ties() {
        let mut frames = FrameSet { ready: 0b10101, due_us: [u32::MAX; FRAME_SLOTS],
                                    ticket: [0; FRAME_SLOTS] };
        frames.due_us[0] = 400_000;
        frames.due_us[4] = 300_000;
        assert_eq!(policy::serial_stream(&frames, frames.ready), Some(4));
        frames.due_us[0] = 300_000;
        frames.ticket[0] = 6;
        frames.ticket[4] = 5;
        assert_eq!(policy::serial_stream(&frames, frames.ready), Some(4));
        frames.ready |= 1 << FRAME_SLOTS;
        assert_eq!(policy::serial_stream(&frames, frames.ready), None);
    }

    #[test]
    fn completed_report_record_lets_the_alarm_use_the_next_cpu_slot() {
        let state = ReadyPair {
            report: Job { cpu_us: 50_000, serial_us: 16_668, deadline_us: 180_000 },
            peer: Job { cpu_us: 30_000, serial_us: 33_334, deadline_us: 121_000 },
            now_us: 60_000,
            serial_ready_us: 60_000,
            frame_us: 16_667,
            observed_cpu_us: 0,
            report_invocations: 2,
            peer_invocations: 1,
            prefer_peer_on_tie: 0,
            background_us: 0,
            reserve_margin_us: 0,
        };
        assert_eq!(policy::report_progress(&state, 1, 25_000), Some(true));
        assert_eq!(policy::report_progress(&state, 0, 25_000), None);
        assert_eq!(policy::report_progress(&state, 2, 25_000), None);
        assert_eq!(policy::report_progress(&state, 1, 60_001), None);
        let release = ReadyPair { observed_cpu_us: 25_000, reserve_margin_us: 2_000, ..state };
        assert_eq!(meldrt_joint_peer_release_order(release, 0, 80_000), 1);
        assert_eq!(meldrt_joint_peer_release_order(release, 2, 80_000), -1);
        assert_eq!(meldrt_joint_peer_release_order(release, 0, 2_000_001), -1);
    }

    #[test]
    fn an_early_deadline_report_can_finish_before_a_long_peer_run() {
        let state = ReadyPair {
            report: Job { cpu_us: 632_000, serial_us: 800_000, deadline_us: 912_000 },
            peer: Job { cpu_us: 632_000, serial_us: 533_334, deadline_us: 1_568_000 },
            now_us: 197_500,
            serial_ready_us: 315_000,
            frame_us: 16_667,
            observed_cpu_us: 78_500,
            report_invocations: 8,
            peer_invocations: 8,
            prefer_peer_on_tie: 0,
            background_us: 266_667,
            reserve_margin_us: 2_000,
        };
        assert_eq!(meldrt_joint_peer_release_order(state, 1, 272_000), 2);
        let urgent = ReadyPair {
            peer: Job { deadline_us: 880_000, ..state.peer },
            ..state
        };
        assert_ne!(meldrt_joint_peer_release_order(urgent, 1, 272_000), 2);
    }

    #[test]
    fn serial_only_holds_a_frame_that_would_cross_the_forecast() {
        assert_eq!(policy::serial_hold(10_000, 28_000, 16_000), 0);
        assert_eq!(policy::serial_hold(20_000, 28_000, 16_000), 8_000);
        assert_eq!(policy::serial_hold(28_000, 28_000, 16_000), 0);
        assert_eq!(policy::serial_hold(29_000, 28_000, 16_000), 0);
    }

    #[test]
    fn serial_burst_never_crosses_the_next_admission_or_blocks_earlier_unpublished_work() {
        assert_eq!(policy::serial_burst_count(12, 16_667, 100_000, 271_000, 294_000), 4);
        assert_eq!(policy::serial_burst_count(8, 16_667, 50_000, 271_000, 294_000), 2);
        assert_eq!(policy::serial_burst_count(8, 16_667, 100_000, 294_000, 271_000), 1);
        assert_eq!(policy::serial_burst_count(1, 16_667, 100_000, u32::MAX, u32::MAX), 1);
        assert_eq!(policy::serial_burst_count(8, 0, 100_000, 1, 1), 1);
    }

    #[test]
    fn short_wire_hold_bounds_background_delay_and_checks_forecast_slack() {
        assert_eq!(policy::foreground_gap(20_000, 16_667, 23_000, 50_000, 16_667, 2_000), 3_000);
        assert_eq!(policy::foreground_gap(20_000, 16_667, 28_000, 50_000, 16_667, 2_000), 0);
        assert_eq!(policy::foreground_gap(20_000, 16_667, 23_000, 40_000, 16_667, 2_000), 0);
        assert_eq!(policy::foreground_gap(23_000, 16_667, 23_000, 50_000, 16_667, 2_000), 0);
    }

    #[test]
    fn reserves_the_first_foreground_result_when_wire_can_spill_across_arrivals() {
        let hold = |until, due| policy::foreground_start_gap(
            19_700, 16_667, 31_000, due, 533_334, 2_000, until, 1_333_334,
        );
        assert_eq!(hold(1_280_000, 650_000), 11_300);
        assert_eq!(hold(1_500_000, 650_000), 0);
        assert_eq!(hold(1_280_000, 550_000), 0);
        assert_eq!(hold(0, 650_000), 0);
    }

    #[test]
    fn a_prefix_reservation_requires_room_for_both_branches_and_the_queue() {
        let hold = |until, due, prefix| policy::first_ready_gap(
            38_400, 16_667, 49_000, due, 50_000, 2_000,
            until, 300_000, 70_000, prefix,
        );
        assert_eq!(hold(400_000, 200_000, true), 12_600);
        assert_eq!(hold(375_000, 200_000, true), 0);
        assert_eq!(hold(300_000, 200_000, true), 0);
        assert_eq!(hold(300_000, 200_000, false), 12_600);
        assert_eq!(hold(400_000, 99_000, true), 0);
        assert_eq!(hold(0, 200_000, false), 0);
    }

    #[test]
    fn a_late_record_may_only_hold_the_link_until_the_padded_forecast() {
        let hold = |now| policy::first_ready_gap(
            now, 16_667, 30_000, 125_000, 16_667, 2_000, 250_000, 100_000, 35_000, false,
        );
        assert_eq!(hold(30_900), 1_100);
        assert_eq!(hold(32_000), 0);
        assert_eq!(hold(14_000), 0);
    }

    #[test]
    fn a_usable_frame_boundary_keeps_cpu_and_serial_overlapped() {
        let mut state = workload(0, 250_000, 0);
        state.peer.deadline_us = 230_000;
        assert_eq!(meldrt_joint_choose(workload(0, 250_000, 0)), 0);
        assert_eq!(meldrt_joint_choose(ReadyPair { frame_us: 0, ..state }), 1);
        state.frame_us = 20_000;
        assert_eq!(meldrt_joint_choose(state), 0);
    }

    #[test]
    fn an_observed_shared_stage_avoids_unnecessary_cpu_deferral() {
        let mut state = ReadyPair {
            report: Job { cpu_us: 180_000, serial_us: 150_000, deadline_us: 720_000 },
            peer: Job { cpu_us: 180_000, serial_us: 16_000, deadline_us: 410_000 },
            now_us: 80_000,
            serial_ready_us: 96_000,
            frame_us: 16_000,
            prefer_peer_on_tie: 0,
            observed_cpu_us: 0,
            report_invocations: 0,
            peer_invocations: 0,
            background_us: 0,
            reserve_margin_us: 0,
        };
        assert_eq!(policy::choose(&state, false), Some(true));
        state.observed_cpu_us = 79_000;
        assert_eq!(policy::choose(&state, false), Some(false));
        state.observed_cpu_us = 100_000;
        assert_eq!(policy::choose(&state, false), None);
    }

    #[test]
    fn a_three_invocation_continuation_changes_the_safe_order() {
        let mut state = workload(240_000, 150_000, 0);
        state.now_us = 79_000;
        state.observed_cpu_us = 79_000;
        state.frame_us = 16_667;
        state.report.deadline_us = 560_000;
        state.peer.deadline_us = 280_000;
        assert_eq!(policy::choose(&state, false), Some(false));
        state.report_invocations = 3;
        assert_eq!(policy::choose(&state, false), Some(true));
        state.report_invocations = 5;
        assert_eq!(policy::choose(&state, false), Some(true));
        state.report_invocations = 6;
        assert_eq!(policy::choose(&state, false), Some(true));
        state.report_invocations = 9;
        assert_eq!(policy::choose(&state, false), None);
    }

    #[test]
    fn telemetry_until_the_next_frame_boundary_can_reverse_the_cpu_order() {
        let mut state = workload(39_000, 100_000, 33_424);
        state.report.deadline_us = 267_001;
        state.peer.cpu_us = 39_000;
        state.peer.serial_us = 8_334;
        state.peer.deadline_us = 103_001;
        state.now_us = 30_212;
        state.observed_cpu_us = 30_212;
        state.frame_us = 16_667;
        assert_eq!(policy::choose(&state, false), Some(false));
        state.background_us = 66_668;
        assert_eq!(policy::choose(&state, false), Some(true));
    }

    #[test]
    fn a_bounded_wire_reservation_can_preserve_deadlines_without_deferring_long_compute() {
        let mut state = workload(30_000, 200_000, 46_667);
        state.now_us = 30_000;
        state.peer.cpu_us = 30_000;
        state.peer.serial_us = 8_334;
        state.peer.deadline_us = 103_000;
        state.frame_us = 16_667;
        state.background_us = 183_333;
        assert_eq!(policy::choose(&state, false), Some(true));
        state.reserve_margin_us = 1_000;
        assert_eq!(policy::choose(&state, false), Some(false));
        assert_eq!(policy::reserve(80_000, 16_667, 90_000, 103_000, 8_334, 1_000), 13_666);
        assert_eq!(policy::reserve(93_666, 16_667, 90_000, 103_000, 8_334, 1_000), 0);
    }
}
