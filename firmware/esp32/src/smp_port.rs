//! Two affinity queues, each with its own Xtensa context and timer.

use core::{arch::asm, cell::RefCell, sync::atomic::{AtomicU32, Ordering}};
use critical_section::Mutex;
use esp_hal::{
    Cpu,
    interrupt::software::SoftwareInterrupt,
    trapframe::TrapFrame,
    xtensa_lx::{interrupt, timer},
};

#[allow(dead_code, unexpected_cfgs)]
#[path = "../../src/kernel/scheduler.rs"]
mod scheduler;
use scheduler::{CAPACITY, IDLE_PRIORITY, Scheduler, Thread};
#[cfg(feature = "phase2-sweep")]
#[allow(dead_code, unexpected_cfgs)]
#[path = "../../src/kernel/inference.rs"]
pub mod inference;

#[cfg(feature = "phase2-sweep")]
#[derive(Clone, Copy)]
struct ModelJob {
    execution: inference::Execution,
    deadline: u32,
    started: u32,
}

const TICK: u32 = 240_000;
const TIMER0: u32 = 1 << 6;
const SOFTWARE0: u32 = 1 << 7;
const STACK_GUARD: u32 = 0x4845_5048;
const STACK_WORDS: usize = if cfg!(feature = "phase2-migrate") { 32 } else { 24 } * 1024 / 4;
const WINDOWED_CALL4: u32 = (1 << 18) | (1 << 16);
const EVENTS: usize = 640;
type Entry = extern "C" fn() -> !;

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Task {
    core: usize,
    thread: Thread,
}

struct Context {
    frame: TrapFrame,
    bottom: usize,
    top: usize,
}

impl Context {
    fn check(&self, frame: &TrapFrame) {
        let sp = frame.A1 as usize;
        assert!((self.bottom + 256..self.top).contains(&sp) && sp % 16 == 0);
        // The stack allocation is permanent and unique within the arena.
        assert_eq!(unsafe { (self.bottom as *const u32).read_volatile() }, STACK_GUARD);
    }
}

struct RunQueue {
    scheduler: Scheduler,
    contexts: [Option<Context>; CAPACITY],
    next_tick: u32,
    ipis: u32,
    online: bool,
    #[cfg(feature = "phase2-sweep")]
    models: [Option<ModelJob>; CAPACITY],
}

impl RunQueue {
    const fn new() -> Self {
        Self { scheduler: Scheduler::new(), contexts: [const { None }; CAPACITY],
               next_tick: 0, ipis: 0, online: false,
               #[cfg(feature = "phase2-sweep")]
               models: [None; CAPACITY] }
    }
}

struct Shared {
    queues: [RunQueue; 2],
    used: usize,
    pro_irq: Option<SoftwareInterrupt<0>>,
    app_irq: Option<SoftwareInterrupt<1>>,
    trace: [[u32; 4]; EVENTS],
    count: usize,
    overflow: usize,
    #[cfg(feature = "phase3-batch")]
    trace_paused: bool,
    #[cfg(feature = "phase2-migrate")]
    transfer: Option<Transfer>,
    #[cfg(feature = "phase3-lookahead")]
    registered: [[Option<RegisteredRelease>; CAPACITY]; 2],
}

static STATE: Mutex<RefCell<Shared>> = Mutex::new(RefCell::new(Shared {
    queues: [const { RunQueue::new() }; 2], used: 0, pro_irq: None, app_irq: None,
    trace: [[0; 4]; EVENTS], count: 0, overflow: 0,
    #[cfg(feature = "phase3-batch")]
    trace_paused: false,
    #[cfg(feature = "phase2-migrate")]
    transfer: None,
    #[cfg(feature = "phase3-lookahead")]
    registered: [[None; CAPACITY]; 2],
}));

#[repr(align(16))]
struct Stacks([u32; STACK_WORDS]);
static mut STACKS: Stacks = Stacks([0; STACK_WORDS]);
static APP_BOOT: AtomicU32 = AtomicU32::new(0);

fn locked<T>(f: impl FnOnce(&mut Shared) -> T) -> T {
    // esp-hal's ESP32 critical section masks local interrupts and acquires
    // the same spinlock on the two cores.
    critical_section::with(|cs| f(&mut STATE.borrow(cs).borrow_mut()))
}

pub fn cpu() -> usize {
    Cpu::current() as usize
}

fn timestamp() -> u32 {
    let read = || esp_hal::time::now().duration_since_epoch().to_micros() as u32;
    let first = read();
    #[cfg(feature = "phase3-placement-holdout")]
    {
        // Both cores hold the latch lock here. Reject an inconsistent
        // hardware latch sample before using it for ordering or deadlines.
        let mut previous = first;
        for _ in 0..4 {
            let current = read();
            if current.wrapping_sub(previous) < 128 {
                return current;
            }
            previous = current;
        }
        panic!("LACT did not produce a consistent timestamp");
    }
    #[cfg(not(feature = "phase3-placement-holdout"))]
    first
}

pub fn time() -> u32 {
    // LACT's latch registers are shared between cores.
    locked(|_| timestamp())
}

fn emit(state: &mut Shared, kind: u32, task: Thread) {
    emit_at(state, timestamp(), kind, task);
}

fn emit_at(state: &mut Shared, stamp: u32, kind: u32, task: Thread) {
    #[cfg(feature = "phase3-batch")]
    if state.trace_paused {
        return;
    }
    if state.count == EVENTS {
        state.overflow += 1;
        return;
    }
    state.trace[state.count] = [stamp, cpu() as u32, kind, task.index() as u32];
    state.count += 1;
}

pub fn trace_len() -> (usize, usize) {
    locked(|state| (state.count, state.overflow))
}

pub fn trace_event(index: usize) -> [u32; 4] {
    locked(|state| state.trace[index])
}

#[cfg(feature = "phase3-batch")]
pub fn pause_trace() {
    locked(|state| state.trace_paused = true);
}

#[cfg(feature = "phase3-batch")]
pub fn report_stack_use() {
    let readings = locked(|state| state.queues.each_ref().map(|queue| {
        queue.contexts.each_ref().map(|context| context.as_ref().map(|c| {
            let first = (c.bottom+4..c.top).step_by(4)
                .find(|&address| unsafe { (address as *const u32).read_volatile() != 0x51ea_39cf })
                .unwrap_or(c.top);
            ((c.top-c.bottom) as u32, (c.top-first) as u32)
        }))
    }));
    unsafe extern "C" {
        fn ets_printf(format: *const core::ffi::c_char, ...) -> core::ffi::c_int;
    }
    for (core, tasks) in readings.into_iter().enumerate() {
        for (task, usage) in tasks.into_iter().enumerate() {
            if let Some((reserved, used)) = usage {
                unsafe { ets_printf(c"HEPHA ESP32 STACK %u %u %u %u\n".as_ptr(),
                                     core as u32, task as u32, reserved, used) };
            }
        }
    }
}

fn request_switch() {
    // Xtensa's internal software interrupt always targets this CPU.
    unsafe { interrupt::set(SOFTWARE0) };
}

pub extern "C" fn idle() -> ! {
    loop {
        unsafe { asm!("waiti 0", options(nostack)) };
    }
}

extern "C" fn enter(entry: Entry) -> ! {
    entry()
}

pub fn spawn(core: usize, entry: Entry, bytes: usize, priority: u8) -> Task {
    locked(|state| {
        assert!(bytes >= 512 && bytes % 16 == 0);
        let queue = &mut state.queues[core];
        assert!(!queue.online);
        let end = state.used + bytes / 4;
        assert!(end <= STACK_WORDS);
        // Reservation stays exclusive for the lifetime of the firmware.
        let bottom = unsafe { (&raw mut STACKS.0).cast::<u32>().add(state.used) };
        let top = unsafe { bottom.add(bytes / 4) };
        let sp = unsafe { top.sub(4) };
        unsafe {
            #[cfg(feature = "phase3-batch")]
            for word in 1..bytes/4-16 {
                bottom.add(word).write_volatile(0x51ea_39cf);
            }
            bottom.write(STACK_GUARD);
            sp.sub(3).write(sp as u32);
        }
        let frame = TrapFrame { PC: enter as usize as u32, PS: WINDOWED_CALL4,
                                A1: sp as u32, A6: entry as usize as u32, ..Default::default() };
        let thread = queue.scheduler.vacant(priority).unwrap();
        queue.scheduler.add(thread, sp.addr(), bottom.addr(), top.addr(), priority);
        queue.contexts[thread.index()] = Some(Context { frame, bottom: bottom.addr(), top: top.addr() });
        state.used = end;
        Task { core, thread }
    })
}

#[esp_hal::ram]
#[unsafe(export_name = "Software0")]
extern "C" fn select(_: u32, frame: &mut TrapFrame) {
    unsafe { interrupt::clear(SOFTWARE0) };
    locked(|state| {
        let queue = &mut state.queues[cpu()];
        let previous = queue.scheduler.running();
        if let Some(thread) = previous {
            let saved = queue.contexts[thread.index()].as_mut().unwrap();
            saved.check(frame);
            saved.frame = *frame;
        }
        let sp = queue.scheduler.switch(frame.A1 as usize);
        let next = queue.scheduler.running().unwrap();
        let chosen = queue.contexts[next.index()].as_ref().unwrap();
        chosen.check(&chosen.frame);
        assert_eq!(sp, chosen.frame.A1 as usize);
        *frame = chosen.frame;
        if previous != Some(next) {
            emit(state, 1, next);
        }
    });
}

#[esp_hal::ram]
#[unsafe(export_name = "Timer0")]
extern "C" fn tick(_: u32, _: &mut TrapFrame) {
    locked(|state| {
        let queue = &mut state.queues[cpu()];
        let intervals = timer::get_cycle_count().wrapping_sub(queue.next_tick) / TICK + 1;
        assert!(intervals <= 16);
        queue.next_tick = queue.next_tick.wrapping_add(intervals * TICK);
        timer::set_ccompare0(queue.next_tick);
        for _ in 0..intervals {
            queue.scheduler.advance_tick();
        }
        let core = cpu();
        #[cfg(feature = "phase3-placement-holdout")]
        release_due_jobs(state, core);
        if state.queues[core].scheduler.needs_switch() {
            request_switch();
        }
    });
}

#[esp_hal::handler]
fn pro_ipi() {
    locked(|state| {
        assert_eq!(cpu(), 0);
        state.pro_irq.as_ref().unwrap().reset();
        handle_ipi(state, 0);
    });
}

#[esp_hal::handler]
fn app_ipi() {
    locked(|state| {
        assert_eq!(cpu(), 1);
        state.app_irq.as_ref().unwrap().reset();
        handle_ipi(state, 1);
    });
}

fn handle_ipi(state: &mut Shared, core: usize) {
    let queue = &mut state.queues[core];
    queue.ipis += 1;
    if queue.scheduler.needs_switch() {
        request_switch();
    }
}

pub fn ipis() -> [u32; 2] {
    locked(|state| [state.queues[0].ipis, state.queues[1].ipis])
}

pub fn app_boot_step() -> u32 {
    APP_BOOT.load(Ordering::Acquire)
}

pub fn start_pro(mut irq: SoftwareInterrupt<0>) -> ! {
    assert_eq!(cpu(), 0);
    locked(|state| {
        irq.set_interrupt_handler(pro_ipi);
        state.pro_irq = Some(irq);
    });
    start()
}

pub fn start_app(mut irq: SoftwareInterrupt<1>) -> ! {
    assert_eq!(cpu(), 1);
    APP_BOOT.store(1, Ordering::Release);
    locked(|state| {
        irq.set_interrupt_handler(app_ipi);
        state.app_irq = Some(irq);
    });
    APP_BOOT.store(2, Ordering::Release);
    start()
}

fn start() -> ! {
    spawn(cpu(), idle, 1024, IDLE_PRIORITY);
    locked(|state| {
        let queue = &mut state.queues[cpu()];
        queue.online = true;
        queue.next_tick = timer::get_cycle_count().wrapping_add(TICK);
        timer::set_ccompare0(queue.next_tick);
        if cpu() == 1 {
            APP_BOOT.store(3, Ordering::Release);
        }
        unsafe { interrupt::enable_mask(TIMER0 | SOFTWARE0) };
        request_switch();
    });
    idle()
}

pub fn notify(task: Task) {
    locked(|state| notify_locked(state, task));
}

fn notify_locked(state: &mut Shared, task: Task) {
    let queue = &mut state.queues[task.core];
    assert!(queue.online);
    queue.scheduler.notify_thread(task.thread, None).unwrap();
    if queue.scheduler.needs_switch() {
        if task.core == cpu() {
            request_switch();
        } else if task.core == 0 {
            state.pro_irq.as_ref().unwrap().raise();
        } else {
            state.app_irq.as_ref().unwrap().raise();
        }
    }
}

pub fn take_notification() {
    let core = cpu();
    let blocked = locked(|state| {
        let thread = state.queues[core].scheduler.take_notification()?;
        emit(state, 2, thread);
        request_switch();
        Some(thread)
    });
    if let Some(thread) = blocked {
        loop {
            let received = locked(|state| state.queues[core].scheduler.delivery(thread));
            if received == Some(0) {
                break;
            }
            core::hint::spin_loop();
        }
    }
}

#[cfg(feature = "phase2-sweep")]
pub fn sleep_ticks(ticks: u32) {
    assert!(ticks > 0 && ticks < (i32::MAX as u32));
    locked(|state| {
        state.queues[cpu()].scheduler.sleep(ticks);
        request_switch();
    });
}

#[cfg(feature = "phase2-sweep")]
pub fn start_model(plan: inference::Plan, deadline: u32) {
    locked(|state| {
        let now = timestamp();
        let queue = &mut state.queues[cpu()];
        let thread = queue.scheduler.running().unwrap();
        let mut execution = inference::Execution::admit(plan).unwrap();
        assert_eq!(execution.start(!cfg!(any(feature = "phase3-batch", feature = "phase3-continuation"))
            && now.wrapping_sub(deadline) as i32 > 0).unwrap(), inference::Status::Running);
        assert!(queue.models[thread.index()].replace(ModelJob {execution, deadline, started: now}).is_none());
    });
}

#[cfg(feature = "phase2-sweep")]
pub fn model_boundary(unit: u16, margin: Option<u32>) -> inference::Status {
    locked(|state| {
        let now = timestamp();
        let queue = &mut state.queues[cpu()];
        let thread = queue.scheduler.running().unwrap();
        let slot = &mut queue.models[thread.index()];
        let job = slot.as_mut().unwrap();
        let status = job.execution.checkpoint(unit, margin, now.wrapping_sub(job.started),
            !cfg!(any(feature = "phase3-batch", feature = "phase3-continuation")) && now.wrapping_sub(job.deadline) as i32 > 0).unwrap();
        if status.terminal() {
            *slot = None;
            if status == inference::Status::EarlyExited {
                emit(state, 3, thread);
            }
        } else {
            job.execution.start(false).unwrap();
            job.started = now;
        }
        status
    })
}

#[cfg(feature = "phase2-migrate")]
struct Transfer {
    request: u32,
    recipient: Task,
    saved: inference::Continuation,
    model: ModelJob,
    sent: u32,
}

#[cfg(feature = "phase3-lookahead")]
#[derive(Clone, Copy)]
struct RegisteredRelease {
    at: u32,
    work_us: u32,
    #[cfg(feature = "phase3-placement-holdout")]
    trigger: Option<Task>,
}

#[cfg(feature = "phase3-lookahead")]
pub fn register_release(worker: Task, at: u32, work_us: u32) {
    locked(|state| {
        let slot = &mut state.registered[worker.core][worker.thread.index()];
        assert!(slot.replace(RegisteredRelease { at, work_us,
            #[cfg(feature = "phase3-placement-holdout")]
            trigger: None,
        }).is_none());
    });
}

#[cfg(feature = "phase3-placement-holdout")]
pub fn schedule_release(worker: Task, at: u32, work_us: u32) {
    locked(|state| {
        let slot = &mut state.registered[worker.core][worker.thread.index()];
        assert!(slot.replace(RegisteredRelease { at, work_us, trigger: Some(worker) }).is_none());
    });
}

#[cfg(feature = "phase3-placement-holdout")]
pub fn registered_release(worker: Task) -> u32 {
    locked(|state| {
        let release = state.registered[worker.core][worker.thread.index()].unwrap();
        assert!(release.trigger.is_none());
        release.at
    })
}

#[cfg(feature = "phase3-placement-holdout")]
fn release_due_jobs(state: &mut Shared, core: usize) {
    if !state.registered[core].iter().flatten().any(|job| job.trigger.is_some()) {
        return;
    }
    let now = timestamp();
    for index in 0..CAPACITY {
        let worker = state.registered[core][index].as_mut().and_then(|job| {
            if now.wrapping_sub(job.at) as i32 >= 0 {
                job.trigger.take().inspect(|_| job.at = now)
            } else {
                None
            }
        });
        if let Some(worker) = worker {
            notify_locked(state, worker);
        }
    }
}

#[cfg(feature = "phase3-lookahead")]
pub fn retire_release(worker: Task) {
    locked(|state| {
        assert!(state.registered[worker.core][worker.thread.index()].take().is_some());
    });
}

#[cfg(feature = "phase2-migrate")]
pub fn move_at_checkpoint(recipient: Task, request: u32, saved: inference::Continuation,
                          remaining_us: u32, publish_activation: impl FnOnce()) -> bool {
    locked(|state| {
        let now = timestamp();
        let cpu = cpu();
        let queue = &state.queues[cpu];
        let thread = queue.scheduler.running().unwrap();
        #[cfg(not(feature = "phase3-lookahead"))]
        let worthwhile = queue.scheduler.runnable_work() > 1;
        #[cfg(feature = "phase3-lookahead")]
        let worthwhile = state.registered[cpu].iter().enumerate()
            .filter(|(i, _)| *i != thread.index())
            .filter_map(|(_, release)| *release)
            .any(|release| {
                let until = (release.at.wrapping_sub(now) as i32).max(0) as u32;
                inference::migration_gain(remaining_us, until, release.work_us, 300) >= 1_000
            });
        let target_idle = state.queues[recipient.core].online
            && state.queues[recipient.core].scheduler.runnable_work() == 0;
        let job = state.queues[cpu].models[thread.index()].as_mut().unwrap();
        let slack = job.deadline.wrapping_sub(now) as i32;
        assert_eq!(job.execution.checkpoint(saved.completed_units, None,
            now.wrapping_sub(job.started), !cfg!(any(feature = "phase3-batch", feature = "phase3-continuation")) && slack < 0).unwrap(),
                   inference::Status::Refining);
        if recipient.core != cpu && worthwhile && target_idle && state.transfer.is_none()
            && slack > remaining_us.saturating_add(1_000) as i32
        {
            job.execution.suspend(saved).unwrap();
            let model = state.queues[cpu].models[thread.index()].take().unwrap();
            publish_activation();
            let sent = if cfg!(feature = "phase3-lookahead") { timestamp() } else { now };
            state.transfer = Some(Transfer { request, recipient, saved, model, sent });
            if cfg!(feature = "phase3-lookahead") {
                emit_at(state, sent, 4, thread);
            } else {
                emit(state, 4, thread);
            }
            notify_locked(state, recipient);
            true
        } else {
            assert_eq!(job.execution.start(false), Ok(inference::Status::Running));
            job.started = now;
            false
        }
    })
}

#[cfg(feature = "phase2-migrate")]
pub fn resume_moved(request: u32, saved: inference::Continuation) -> Option<u32> {
    locked(|state| {
        let now = timestamp();
        let cpu = cpu();
        let thread = state.queues[cpu].scheduler.running().unwrap();
        let pending = state.transfer.as_ref()?;
        if pending.recipient != (Task { core: cpu, thread }) || pending.request != request
            || pending.saved != saved || state.queues[cpu].models[thread.index()].is_some()
        {
            return None;
        }
        let mut transfer = state.transfer.take().unwrap();
        let job = &mut transfer.model;
        let status = job.execution.resume(saved, !cfg!(any(feature = "phase3-batch", feature = "phase3-continuation"))
            && now.wrapping_sub(job.deadline) as i32 > 0).unwrap();
        if status != inference::Status::Refining {
            return None;
        }
        assert_eq!(job.execution.start(false), Ok(inference::Status::Running));
        job.started = now;
        state.queues[cpu].models[thread.index()] = Some(transfer.model);
        let done = if cfg!(feature = "phase3-lookahead") {
            let stamp = timestamp();
            emit_at(state, stamp, 5, thread);
            stamp
        } else {
            emit(state, 5, thread);
            now
        };
        Some(done.wrapping_sub(transfer.sent))
    })
}

#[cfg(feature = "phase3-runtime")]
pub fn notify_model_start(local: Task, peer: Task, competing: Task, peer_due: u32, due: u32,
                          record_core: impl FnOnce(bool)) {
    locked(|state| {
        let source = &state.queues[local.core];
        let remote = &state.queues[peer.core];
        let earlier_local = (peer_due.wrapping_sub(due) as i32) < 0
            && state.registered[competing.core][competing.thread.index()].is_some()
            && source.scheduler.runnable_work() != 0;
        let on_peer = earlier_local && remote.online && remote.scheduler.runnable_work() == 0;
        record_core(on_peer);
        if on_peer {
            notify_locked(state, peer);
        } else {
            // Keep the native priority ordering when the two deadlines match.
            let priority = if earlier_local { 12 } else { 10 };
            state.queues[local.core].scheduler.set_worker_priority(local.thread, priority);
            notify_locked(state, local);
        }
    });
}

#[cfg(feature = "phase2-migrate")]
pub fn notify_idlest(local: Task, remote: Task) {
    locked(|state| {
        let waiting = |task: Task| state.queues[task.core].scheduler.runnable_work();
        let chosen = if waiting(local) > 1 && waiting(remote) == 0 { remote } else { local };
        notify_locked(state, chosen);
    })
}
