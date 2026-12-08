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
#[allow(dead_code)]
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
    #[cfg(feature = "phase2-migrate")]
    transfer: Option<Transfer>,
}

static STATE: Mutex<RefCell<Shared>> = Mutex::new(RefCell::new(Shared {
    queues: [const { RunQueue::new() }; 2], used: 0, pro_irq: None, app_irq: None,
    trace: [[0; 4]; EVENTS], count: 0, overflow: 0,
    #[cfg(feature = "phase2-migrate")]
    transfer: None,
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
    esp_hal::time::now().duration_since_epoch().to_micros() as u32
}

pub fn time() -> u32 {
    // LACT's latch registers are shared between cores.
    locked(|_| timestamp())
}

fn emit(state: &mut Shared, kind: u32, task: Thread) {
    if state.count == EVENTS {
        state.overflow += 1;
        return;
    }
    state.trace[state.count] = [timestamp(), cpu() as u32, kind, task.index() as u32];
    state.count += 1;
}

pub fn trace_len() -> (usize, usize) {
    locked(|state| (state.count, state.overflow))
}

pub fn trace_event(index: usize) -> [u32; 4] {
    locked(|state| state.trace[index])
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
        if queue.scheduler.needs_switch() {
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
        assert_eq!(execution.start(now.wrapping_sub(deadline) as i32 > 0).unwrap(), inference::Status::Running);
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
                                              now.wrapping_sub(job.deadline) as i32 > 0).unwrap();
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

#[cfg(feature = "phase2-migrate")]
pub fn move_at_checkpoint(recipient: Task, request: u32, saved: inference::Continuation,
                          remaining_us: u32, publish_activation: impl FnOnce()) -> bool {
    locked(|state| {
        let now = timestamp();
        let cpu = cpu();
        let queue = &state.queues[cpu];
        let thread = queue.scheduler.running().unwrap();
        let source_busy = queue.scheduler.runnable_work() > 1;
        let target_idle = state.queues[recipient.core].online
            && state.queues[recipient.core].scheduler.runnable_work() == 0;
        let job = state.queues[cpu].models[thread.index()].as_mut().unwrap();
        let slack = job.deadline.wrapping_sub(now) as i32;
        assert_eq!(job.execution.checkpoint(saved.completed_units, None,
                                            now.wrapping_sub(job.started), slack < 0).unwrap(),
                   inference::Status::Refining);
        if recipient.core != cpu && source_busy && target_idle && state.transfer.is_none()
            && slack > remaining_us.saturating_add(1_000) as i32
        {
            job.execution.suspend(saved).unwrap();
            let model = state.queues[cpu].models[thread.index()].take().unwrap();
            publish_activation();
            state.transfer = Some(Transfer { request, recipient, saved, model, sent: now });
            emit(state, 4, thread);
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
        let status = job.execution.resume(saved, now.wrapping_sub(job.deadline) as i32 > 0).unwrap();
        if status != inference::Status::Refining {
            return None;
        }
        assert_eq!(job.execution.start(false), Ok(inference::Status::Running));
        job.started = now;
        state.queues[cpu].models[thread.index()] = Some(transfer.model);
        emit(state, 5, thread);
        Some(now.wrapping_sub(transfer.sent))
    })
}

#[cfg(feature = "phase2-migrate")]
pub fn notify_idlest(local: Task, remote: Task) {
    locked(|state| {
        let waiting = |task: Task| state.queues[task.core].scheduler.runnable_work();
        let chosen = if waiting(local) > 1 && waiting(remote) == 0 { remote } else { local };
        notify_locked(state, chosen);
    })
}
