//! Kernel-owned inference jobs and safe scheduling boundaries.

use core::cell::RefCell;
use cortex_m::{asm, interrupt::Mutex, peripheral::{DWT, SCB, scb::VectActive}};

use super::{Thread, arch, inference::{Continuation, Execution, Plan, Status}, locked, require_task,
           scheduler::CAPACITY, trace, user};

const MAX_INTERVAL: u32 = (i32::MAX as u32) / 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Work {
    Inference { model: u16, instance: u16 },
    Service,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    Fixed,
    StageAware,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    owner: Thread,
    generation: u32,
}

#[derive(Clone, Copy)]
pub struct Request {
    pub id: u32,
    pub work: Work,
    pub deadline_cycles: u32,
    pub cpu_budget_cycles: u32,
    pub result_bytes: u16,
    pub depends_on: Option<Ticket>,
    pub policy: Policy,
}

#[derive(Clone, Copy)]
pub struct Platform {
    pub cycles_per_tick: u32,
    pub cycles_per_uart_byte: u32,
    pub handoff_cost_cycles: u32,
    pub maximum_handoff_ticks: u8,
}

#[derive(Clone, Copy)]
pub enum Boundary {
    KeepRunning,
    MayHandoff,
}

#[derive(Clone, Copy)]
pub struct Progress {
    pub stage: u16,
    pub completed_units: u16,
    pub remaining_cpu_cycles: u32,
    pub pending_result_bytes: u16,
    pub boundary: Boundary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Active,
    Stale,
    Ownership,
    Stage,
    Dependency,
    DeadlineMissed,
}

#[derive(Clone, Copy)]
pub struct Snapshot {
    pub id: u32,
    pub work: Work,
    pub stage: u16,
    pub completed_units: u16,
    pub observed_stage_cycles: u32,
    pub remaining_cpu_cycles: u32,
    pub pending_result_bytes: u16,
    pub remaining_deadline_cycles: i32,
    pub ready_mask: u32,
    pub blocked_mask: u32,
    pub queued_uart_bytes: u32,
    pub uart_busy: bool,
    pub uart_available_in_cycles: u32,
    pub execution_window_cycles: u32,
    pub successor_deadline_cycles: Option<i32>,
    pub dependency_pending: bool,
    pub core: u8,
}

#[derive(Clone, Copy)]
pub struct Checkpoint {
    pub observed_cycles: u32,
    pub handed_to: Option<Thread>,
}

#[derive(Clone, Copy)]
pub struct InferenceCheckpoint {
    pub measurement: Checkpoint,
    pub status: Status,
    pub elapsed_cycles: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResumeToken {
    ticket: Ticket,
    continuation: Continuation,
}

pub struct Suspension {
    pub token: ResumeToken,
    pub save_cycles: u32,
}

#[derive(Clone, Copy)]
struct Job {
    ticket: Ticket,
    request: Request,
    released: u32,
    stage: u16,
    units: u16,
    stage_started: Option<u32>,
    observed: u32,
    cpu: u32,
    bytes: u16,
    has_handed_off: bool,
    execution: Option<Execution>,
}

impl Job {
    fn deadline_left(self, now: u32) -> i32 {
        self.released.wrapping_add(self.request.deadline_cycles).wrapping_sub(now) as i32
    }
}

#[derive(Clone, Copy)]
struct Slot {
    generation: u32,
    job: Option<Job>,
    last_completed: Option<Ticket>,
}

struct State {
    slots: [Slot; CAPACITY],
    platform: Option<Platform>,
    waiting_bytes: u32,
    active_wire: Option<(u32, u32)>,
}

static STATE: Mutex<RefCell<State>> = Mutex::new(RefCell::new(State {
    slots: [Slot { generation: 0, job: None, last_completed: None }; CAPACITY],
    platform: None,
    waiting_bytes: 0,
    active_wire: None,
}));

fn now() -> u32 {
    DWT::cycle_count()
}

fn task_job(state: &mut State, thread: Thread, ticket: Ticket) -> Result<&mut Job, Error> {
    if thread != ticket.owner {
        return Err(Error::Ownership);
    }
    state.slots[thread.index()].job.as_mut().filter(|job| job.ticket == ticket).ok_or(Error::Stale)
}

impl State {
    fn wire_delay(&self, stamp: u32) -> u32 {
        let platform = self.platform.expect("configured platform");
        let in_flight = self.active_wire.map_or(0, |(start, duration)| {
            // DMA may have finished filling the FIFO before the line becomes idle.
            duration.saturating_sub(stamp.wrapping_sub(start))
        });
        in_flight.saturating_add(self.waiting_bytes.saturating_mul(platform.cycles_per_uart_byte))
    }
}

pub fn configure(platform: Platform) {
    assert!(platform.cycles_per_tick > platform.handoff_cost_cycles
        && platform.cycles_per_uart_byte != 0 && platform.cycles_per_tick <= MAX_INTERVAL
        && (2..=16).contains(&platform.maximum_handoff_ticks));
    locked(|_, cs| {
        let mut state = STATE.borrow(cs).borrow_mut();
        assert!(state.platform.is_none());
        state.platform = Some(platform);
    });
}

/// Register from the privileged release task, before posting the worker's mailbox.
pub fn release(worker: Thread, request: Request) -> Result<Ticket, Error> {
    require_task();
    admit(worker, request, None)
}

/// Bind a hardware release before making its worker ready.
pub fn release_from_interrupt(worker: Thread, request: Request) -> Result<Ticket, Error> {
    assert_ne!(SCB::vect_active(), VectActive::ThreadMode);
    admit(worker, request, None)
}

/// Bind the application's immutable quality requirements before admission.
pub fn release_inference(worker: Thread, request: Request, plan: Plan) -> Result<Ticket, Error> {
    if user::unprivileged() {
        return Err(Error::Ownership);
    }
    require_task();
    if !matches!(request.work, Work::Inference { .. }) {
        return Err(Error::Invalid);
    }
    admit(worker, request, Some(Execution::admit(plan).map_err(|_| Error::Invalid)?))
}

fn admit(worker: Thread, mut request: Request, execution: Option<Execution>) -> Result<Ticket, Error> {
    if request.id == 0 || request.deadline_cycles == 0 || request.deadline_cycles > MAX_INTERVAL
        || request.cpu_budget_cycles > MAX_INTERVAL
    {
        return Err(Error::Invalid);
    }
    locked(|scheduler, cs| {
        let mut state = STATE.borrow(cs).borrow_mut();
        let platform = state.platform.ok_or(Error::Invalid)?;
        if !scheduler.accepts_job(worker)
            || u32::from(request.result_bytes).saturating_mul(platform.cycles_per_uart_byte) > MAX_INTERVAL
            || state.slots.iter().any(|slot| slot.job.is_some_and(|job| job.request.id == request.id))
        {
            return Err(Error::Invalid);
        }
        if let Some(dependency) = request.depends_on {
            if dependency.owner == worker {
                return Err(Error::Dependency);
            }
            let predecessor = &state.slots[dependency.owner.index()];
            if predecessor.last_completed == Some(dependency) {
                request.depends_on = None;
            } else if !predecessor.job.is_some_and(|job| job.ticket == dependency) {
                return Err(Error::Dependency);
            }
        }
        let slot = &mut state.slots[worker.index()];
        if slot.job.is_some() {
            return Err(Error::Active);
        }
        slot.generation = slot.generation.checked_add(1).ok_or(Error::Invalid)?;
        let ticket = Ticket { owner: worker, generation: slot.generation };
        slot.job = Some(Job {
            ticket, released: now(), request, stage: 0, units: 0, stage_started: None,
            observed: 0, cpu: request.cpu_budget_cycles, bytes: request.result_bytes,
            has_handed_off: false, execution,
        });
        trace::task(trace::Kind::Release, worker, request.id);
        Ok(ticket)
    })
}

pub fn begin(ticket: Ticket, stage: u16) -> Result<(), Error> {
    if user::unprivileged() {
        return Err(Error::Ownership);
    }
    require_task();
    begin_bound(ticket, stage)
}

fn begin_bound(ticket: Ticket, stage: u16) -> Result<(), Error> {
    locked(|scheduler, cs| {
        let thread = scheduler.running().ok_or(Error::Ownership)?;
        let mut state = STATE.borrow(cs).borrow_mut();
        let job = task_job(&mut state, thread, ticket)?;
        if job.request.depends_on.is_some() {
            return Err(Error::Dependency);
        }
        if job.stage_started.is_some() || job.stage != stage {
            return Err(Error::Stage);
        }
        let stamp = now();
        let expired = job.deadline_left(stamp) < 0;
        if let Some(execution) = &mut job.execution {
            if execution.start(expired).map_err(|_| Error::Stage)? == Status::DeadlineMissed {
                job.cpu = 0;
                job.bytes = 0;
                return Err(Error::DeadlineMissed);
            }
        }
        job.stage_started = Some(stamp);
        trace::task(trace::Kind::StageBegin, thread, u32::from(stage));
        Ok(())
    })
}

pub fn checkpoint(ticket: Ticket, progress: Progress) -> Result<Checkpoint, Error> {
    record_checkpoint(ticket, progress, None).map(|(result, _)| result)
}

pub fn inference_checkpoint(
    ticket: Ticket, progress: Progress, exit_margin: Option<u32>,
) -> Result<InferenceCheckpoint, Error> {
    let (measurement, execution) = record_checkpoint(ticket, progress, Some(exit_margin))?;
    let execution = execution.ok_or(Error::Invalid)?;
    Ok(InferenceCheckpoint { measurement, status: execution.status,
                             elapsed_cycles: execution.elapsed_cycles })
}

/// Save a completed unit and offer a bounded slot to a ready peer.
pub fn suspend_for_ready(ticket: Ticket, continuation: Continuation)
    -> Result<Option<Suspension>, Error>
{
    suspend(ticket, continuation, false)
}

/// Offer the ready peer a slot when its urgent work benefits the combined plan.
pub fn consider_suspension(ticket: Ticket, continuation: Continuation)
    -> Result<Option<Suspension>, Error>
{
    suspend(ticket, continuation, true)
}

fn suspend(ticket: Ticket, continuation: Continuation, automatic: bool)
    -> Result<Option<Suspension>, Error>
{
    if user::unprivileged() {
        return Err(Error::Ownership);
    }
    require_task();
    suspend_bound(ticket, continuation, automatic)
}

fn suspend_bound(ticket: Ticket, continuation: Continuation, automatic: bool)
    -> Result<Option<Suspension>, Error>
{
    let started = now();
    let saved = locked(|scheduler, cs| {
        let thread = scheduler.running().ok_or(Error::Ownership)?;
        let peer = scheduler.coordination_successor();
        let mut state = STATE.borrow(cs).borrow_mut();
        let current = *task_job(&mut state, thread, ticket)?;
        let stamp = now();
        if current.deadline_left(stamp) < 0 {
            return Err(Error::DeadlineMissed);
        }
        let mut execution = current.execution.ok_or(Error::Invalid)?;
        execution.suspend(continuation).map_err(|_| Error::Stage)?;
        let Some(peer) = peer else { return Ok(None) };
        let ticks = if automatic {
            if current.request.policy != Policy::StageAware {
                return Ok(None);
            }
            let Some(next) = state.slots[peer.index()].job else { return Ok(None) };
            let platform = state.platform.ok_or(Error::Invalid)?;
            let window = next.cpu.saturating_add(platform.handoff_cost_cycles)
                .div_ceil(platform.cycles_per_tick) + 1;
            if next.request.depends_on.is_some() || next.stage_started.is_some()
                || window > u32::from(platform.maximum_handoff_ticks)
                || !prefer_peer(stamp, state.wire_delay(stamp), platform, current, next)
            {
                return Ok(None);
            }
            window as u8
        } else {
            2
        };
        if !scheduler.offer_handoff_for(peer, ticks) {
            return Ok(None);
        }
        state.slots[thread.index()].job.as_mut().unwrap().execution = Some(execution);
        trace::task(trace::Kind::SuspendInference, thread, u32::from(continuation.completed_units));
        trace::task(trace::Kind::Handoff, thread, peer.index() as u32);
        let save_cycles = now().wrapping_sub(started);
        arch::request_switch();
        Ok(Some(Suspension { token: ResumeToken { ticket, continuation }, save_cycles }))
    });
    asm::isb();
    saved
}

/// Consume the suspended unit belonging to the current task and workspace.
pub fn resume(saved: ResumeToken, continuation: Continuation) -> Result<Status, Error> {
    if user::unprivileged() {
        return Err(Error::Ownership);
    }
    require_task();
    resume_bound(saved, continuation)
}

fn resume_bound(saved: ResumeToken, continuation: Continuation) -> Result<Status, Error> {
    if saved.continuation != continuation {
        return Err(Error::Stage);
    }
    locked(|scheduler, cs| {
        let thread = scheduler.running().ok_or(Error::Ownership)?;
        let mut state = STATE.borrow(cs).borrow_mut();
        let job = task_job(&mut state, thread, saved.ticket)?;
        let expired = job.deadline_left(now()) < 0;
        let execution = job.execution.as_mut().ok_or(Error::Invalid)?;
        let status = execution.resume(continuation, expired).map_err(|_| Error::Stage)?;
        if status == Status::DeadlineMissed {
            job.cpu = 0;
            job.bytes = 0;
        }
        trace::task(trace::Kind::ResumeInference, thread, u32::from(continuation.completed_units));
        Ok(status)
    })
}

pub fn cancel(ticket: Ticket) -> Result<(), Error> {
    if user::unprivileged() {
        return Err(Error::Ownership);
    }
    require_task();
    locked(|scheduler, cs| {
        let thread = scheduler.running().ok_or(Error::Ownership)?;
        let mut state = STATE.borrow(cs).borrow_mut();
        let job = task_job(&mut state, thread, ticket)?;
        let execution = job.execution.as_mut().ok_or(Error::Invalid)?;
        execution.cancel().map_err(|_| Error::Stage)?;
        job.stage_started = None;
        job.cpu = 0;
        job.bytes = 0;
        trace::task(trace::Kind::CancelInference, thread, job.request.id);
        Ok(())
    })
}

pub(super) fn retire_owner(thread: Thread) {
    cortex_m::interrupt::free(|cs| {
        let mut state = STATE.borrow(cs).borrow_mut();
        if let Some(job) = state.slots[thread.index()].job.take() {
            trace::task(trace::Kind::CancelInference, thread, job.request.id);
            cancel_unrunnable_dependents(&mut state);
        }
    });
}

fn cancel_unrunnable_dependents(state: &mut State) {
    // Admission requires an already active predecessor, so the graph is acyclic.
    for _ in 0..CAPACITY {
        let mut removed = false;
        for slot in 0..CAPACITY {
            let Some(job) = state.slots[slot].job else { continue };
            let Some(source) = job.request.depends_on else { continue };
            if !state.slots[source.owner.index()].job.is_some_and(|job| job.ticket == source) {
                state.slots[slot].job = None;
                trace::task(trace::Kind::CancelInference, job.ticket.owner, job.request.id);
                removed = true;
            }
        }
        if !removed {
            break;
        }
    }
}

fn record_checkpoint(
    ticket: Ticket, progress: Progress, exit_report: Option<Option<u32>>,
) -> Result<(Checkpoint, Option<Execution>), Error> {
    if user::unprivileged() {
        return Err(Error::Ownership);
    }
    require_task();
    checkpoint_bound(ticket, progress, exit_report)
}

fn checkpoint_bound(
    ticket: Ticket, progress: Progress, exit_report: Option<Option<u32>>,
) -> Result<(Checkpoint, Option<Execution>), Error> {
    let result = locked(|scheduler, cs| {
        let thread = scheduler.running().ok_or(Error::Ownership)?;
        let mut state = STATE.borrow(cs).borrow_mut();
        let stamp = now();
        let current = {
            let job = task_job(&mut state, thread, ticket)?;
            let started = job.stage_started.ok_or(Error::Stage)?;
            if progress.stage != job.stage || progress.completed_units <= job.units
                || progress.remaining_cpu_cycles > job.cpu
                || progress.pending_result_bytes > job.request.result_bytes
                || job.stage == u16::MAX
                || job.execution.is_some() != exit_report.is_some()
            {
                return Err(Error::Stage);
            }
            let observed = stamp.wrapping_sub(started);
            let expired = job.deadline_left(stamp) < 0;
            if let (Some(execution), Some(margin)) = (&mut job.execution, exit_report) {
                let status = execution.checkpoint(progress.completed_units, margin, observed, expired)
                    .map_err(|_| Error::Stage)?;
                if status == Status::EarlyExited {
                    trace::task(trace::Kind::EarlyExit, thread, u32::from(progress.completed_units));
                }
            }
            let terminal = job.execution.is_some_and(|execution| execution.status.terminal());
            job.stage_started = None;
            job.stage += 1;
            job.units = progress.completed_units;
            job.observed = observed;
            job.cpu = if terminal { 0 } else { progress.remaining_cpu_cycles };
            job.bytes = if terminal { 0 } else { progress.pending_result_bytes };
            *job
        };
        trace::task(trace::Kind::StageEnd, thread, u32::from(progress.stage));
        let mut outcome = Checkpoint { observed_cycles: current.observed, handed_to: None };
        if current.request.policy == Policy::Fixed || current.has_handed_off
            || !matches!(current.request.work, Work::Inference { .. })
            || !matches!(progress.boundary, Boundary::MayHandoff) || current.cpu == 0
        {
            return Ok((outcome, current.execution));
        }
        let Some(peer) = scheduler.coordination_successor() else { return Ok((outcome, current.execution)) };
        let Some(next) = state.slots[peer.index()].job else { return Ok((outcome, current.execution)) };
        let platform = state.platform.expect("configured platform");
        let window = next.cpu.saturating_add(platform.handoff_cost_cycles)
            .div_ceil(platform.cycles_per_tick) + 1;
        if window <= u32::from(platform.maximum_handoff_ticks)
            && next.request.depends_on.is_none() && next.stage_started.is_none()
            && prefer_peer(stamp, state.wire_delay(stamp), platform, current, next)
            && scheduler.offer_handoff_for(peer, window as u8)
        {
            state.slots[thread.index()].job.as_mut().unwrap().has_handed_off = true;
            trace::task(trace::Kind::Handoff, thread, peer.index() as u32);
            arch::request_switch();
            outcome.handed_to = Some(peer);
        }
        Ok((outcome, current.execution))
    });
    asm::isb();
    result
}

pub fn finish(ticket: Ticket) -> Result<(), Error> {
    if user::unprivileged() {
        return Err(Error::Ownership);
    }
    require_task();
    finish_bound(ticket)
}

fn finish_bound(ticket: Ticket) -> Result<(), Error> {
    locked(|scheduler, cs| {
        let thread = scheduler.running().ok_or(Error::Ownership)?;
        let mut state = STATE.borrow(cs).borrow_mut();
        let job = task_job(&mut state, thread, ticket)?;
        let finished = job.execution.map_or(job.stage != 0, |e| e.status.terminal());
        if job.stage_started.is_some() || !finished || job.cpu != 0 || job.bytes != 0
            || job.request.depends_on.is_some()
        {
            return Err(Error::Stage);
        }
        let success = job.execution.map_or(true, |e| e.status.succeeded());
        trace::task(trace::Kind::Finish, thread, job.request.id);
        let slot = &mut state.slots[thread.index()];
        slot.job = None;
        if success {
            slot.last_completed = Some(ticket);
            for successor in &mut state.slots {
                if let Some(job) = successor.job.as_mut() {
                    if job.request.depends_on == Some(ticket) {
                        job.request.depends_on = None;
                    }
                }
            }
        } else {
            cancel_unrunnable_dependents(&mut state);
        }
        Ok(())
    })
}

#[cfg(feature = "phase3-protected")]
pub(super) fn protected_inference(worker: Thread, bytes: u16, op: u32, cmd: user::InferenceCommand)
    -> Result<u32, user::Error>
{
    use user::InferenceOp;
    let job = locked(|scheduler, cs| {
        if scheduler.running() != Some(worker) {
            return Err(user::Error::Denied);
        }
        STATE.borrow(cs).borrow().slots[worker.index()].job.ok_or(user::Error::Denied)
    })?;
    let execution = job.execution.ok_or(user::Error::Denied)?;
    let ticket = job.ticket;
    let token = ticket.generation.checked_mul(CAPACITY as u32)
        .and_then(|generation| generation.checked_add(worker.index() as u32))
        .ok_or(user::Error::Invalid)?;
    if op == InferenceOp::Claim as u32 {
        return if cmd.token == job.request.id { Ok(token) } else { Err(user::Error::Denied) };
    }
    if cmd.token != token {
        return Err(user::Error::Denied);
    }
    let unit = u16::try_from(cmd.unit).map_err(|_| user::Error::Invalid)?;
    let continuation = Continuation { completed_units: unit, activation_bytes: bytes };
    let map_error = |error| match error {
        Error::DeadlineMissed => user::Error::TimedOut,
        Error::Stale | Error::Ownership => user::Error::Denied,
        _ => user::Error::Invalid,
    };
    if op == InferenceOp::Begin as u32 {
        return begin_bound(ticket, unit).map(|_| 0).map_err(map_error);
    }
    if op == InferenceOp::Resume as u32 {
        return resume_bound(ResumeToken { ticket, continuation }, continuation)
            .map(|status| if status == Status::Refining { 0 } else { 4 }).map_err(map_error);
    }
    if op == InferenceOp::Finish as u32 {
        return finish_bound(ticket).map(|_| 0).map_err(map_error);
    }
    if op == InferenceOp::Clock as u32 {
        return Ok(now());
    }
    if op != InferenceOp::Checkpoint as u32 || unit == 0 || unit > execution.planned_units() {
        return Err(user::Error::Invalid);
    }
    let total = u32::from(execution.planned_units());
    let remaining = u64::from(job.request.cpu_budget_cycles) * u64::from(total - u32::from(unit))
        / u64::from(total);
    let (measurement, updated) = checkpoint_bound(ticket, Progress {
        stage: unit-1, completed_units: unit, remaining_cpu_cycles: remaining as u32,
        pending_result_bytes: job.bytes, boundary: Boundary::KeepRunning,
    }, Some((cmd.margin != u32::MAX).then_some(cmd.margin))).map_err(map_error)?;
    let status = updated.unwrap().status;
    let decision = match status {
        Status::Refining => suspend_bound(ticket, continuation, true)
            .map(|saved| u32::from(saved.is_some())).map_err(map_error),
        Status::EarlyExited => Ok(2),
        Status::Completed => Ok(3),
        Status::DeadlineMissed => Ok(4),
        _ => Err(user::Error::Invalid),
    }?;
    Ok((measurement.observed_cycles.min(u32::MAX >> 3) << 3) | decision)
}

pub fn snapshot(ticket: Ticket) -> Result<Snapshot, Error> {
    require_task();
    locked(|scheduler, cs| {
        let thread = scheduler.running().ok_or(Error::Ownership)?;
        let mut state = STATE.borrow(cs).borrow_mut();
        let job = *task_job(&mut state, thread, ticket)?;
        let stamp = now();
        let (ready_mask, blocked_mask) = scheduler.masks();
        Ok(Snapshot {
            id: job.request.id, work: job.request.work, stage: job.stage, completed_units: job.units,
            observed_stage_cycles: job.observed, remaining_cpu_cycles: job.cpu,
            pending_result_bytes: job.bytes, dependency_pending: job.request.depends_on.is_some(),
            remaining_deadline_cycles: job.deadline_left(stamp), ready_mask, blocked_mask,
            queued_uart_bytes: state.waiting_bytes, uart_busy: state.active_wire.is_some(),
            uart_available_in_cycles: state.wire_delay(stamp), core: 0,
            execution_window_cycles: state.platform.map_or(0, |p| {
                (u32::from(p.maximum_handoff_ticks) - 1).saturating_mul(p.cycles_per_tick)
            }),
            successor_deadline_cycles: scheduler.coordination_successor()
                .and_then(|peer| state.slots[peer.index()].job)
                .map(|peer| peer.deadline_left(stamp)),
        })
    })
}

pub fn operator(ticket: Ticket, id: u16, start: bool) -> Result<(), Error> {
    require_task();
    locked(|scheduler, cs| {
        let thread = scheduler.running().ok_or(Error::Ownership)?;
        let mut state = STATE.borrow(cs).borrow_mut();
        let job = task_job(&mut state, thread, ticket)?;
        if job.stage_started.is_none() {
            return Err(Error::Stage);
        }
        let kind = if start { trace::Kind::OperatorBegin } else { trace::Kind::OperatorEnd };
        trace::task(kind, thread, u32::from(id));
        Ok(())
    })
}

pub fn queue_uart(bytes: u16) {
    locked(|_, cs| {
        let mut state = STATE.borrow(cs).borrow_mut();
        state.waiting_bytes = state.waiting_bytes.checked_add(u32::from(bytes)).unwrap();
        trace::wire(trace::Kind::WireQueue, u32::from(bytes));
    });
}

pub fn start_uart(bytes: usize) {
    locked(|_, cs| {
        let mut state = STATE.borrow(cs).borrow_mut();
        if let Some(platform) = state.platform {
            assert!(state.active_wire.is_none() && state.waiting_bytes >= bytes as u32);
            state.waiting_bytes -= bytes as u32;
            let duration = (bytes as u32).saturating_mul(platform.cycles_per_uart_byte);
            state.active_wire = Some((now(), duration));
            trace::wire(trace::Kind::WireStart, bytes as u32);
        }
    });
}

pub fn dma_complete() {
    trace::wire(trace::Kind::DmaComplete, 0);
}

pub fn finish_uart() {
    locked(|_, cs| {
        let mut state = STATE.borrow(cs).borrow_mut();
        state.active_wire = None;
        trace::wire(trace::Kind::WireComplete, 0);
    });
}

fn prefer_peer(now: u32, wire: u32, platform: Platform, a: Job, b: Job) -> bool {
    // The caller reserves full ticks for the peer and charges one extra
    // tick for entry at an arbitrary phase of the timer.
    let project = |first: Job, second: Job, overhead: u32| {
        let cpu1 = overhead + first.cpu;
        let cpu2 = cpu1 + second.cpu;
        let end1 = if first.bytes == 0 { cpu1 } else {
            cpu1.max(wire).saturating_add(u32::from(first.bytes) * platform.cycles_per_uart_byte)
        };
        let wire2 = if first.bytes == 0 { wire } else { end1 };
        let end2 = if second.bytes == 0 { cpu2 } else {
            cpu2.max(wire2).saturating_add(u32::from(second.bytes) * platform.cycles_per_uart_byte)
        };
        let feasible = |job: Job, end: u32| {
            let due = job.deadline_left(now);
            due > 0 && end <= due as u32
        };
        (feasible(first, end1) && feasible(second, end2), end1.max(end2))
    };
    let keep = project(a, b, 0);
    let swap = project(b, a, platform.handoff_cost_cycles);
    swap.0 && (!keep.0 || swap.1.saturating_add(platform.handoff_cost_cycles) < keep.1)
}
