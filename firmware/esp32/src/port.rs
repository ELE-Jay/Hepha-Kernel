//! Xtensa context and UART interrupt binding for the shared Rust scheduler.

use core::{arch::asm, cell::UnsafeCell};
use esp_hal::{
    Blocking, clock::Clocks,
    interrupt::InterruptConfigurable,
    trapframe::TrapFrame,
    uart::{Uart, UartInterrupt},
    xtensa_lx::{interrupt, timer},
};

#[allow(dead_code)] // The same scheduler also backs the Cortex-M IPC API.
#[path = "../../src/kernel/scheduler.rs"]
mod scheduler;
pub use scheduler::Thread;
use scheduler::{CAPACITY, Channel, IDLE_PRIORITY, Scheduler};

pub const CPU_HZ: u32 = 240_000_000;
pub const CYCLES_PER_US: u32 = CPU_HZ / 1_000_000;
const TICK_CYCLES: u32 = CPU_HZ / 1000;
const TIMER0: u32 = 1 << 6;
const SOFTWARE0: u32 = 1 << 7;
const WINDOWED_CALL4: u32 = (1 << 18) | (1 << 16);
const STACK_WORDS: usize = 20 * 1024 / 4;
const STACK_GUARD: u32 = 0x4845_5048;
const UART: Channel = Channel::Semaphore(1);
type Entry = extern "C" fn() -> !;

pub struct ProCpu<T>(pub UnsafeCell<T>);
// Only PRO CPU enters this image. Access to shared state masks that CPU's interrupts.
unsafe impl<T> Sync for ProCpu<T> {}

impl<T: Copy> ProCpu<T> {
    pub fn read(&self) -> T {
        masked(|| unsafe { *self.0.get() })
    }
}

#[repr(align(16))]
struct StackArena([u32; STACK_WORDS]);

struct Context {
    frame: TrapFrame,
    bottom: usize,
    top: usize,
}

impl Context {
    fn check(&self, frame: &TrapFrame) {
        let sp = frame.A1 as usize;
        assert!((self.bottom + 256..self.top).contains(&sp) && sp % 16 == 0);
        assert_eq!(unsafe { (self.bottom as *const u32).read_volatile() }, STACK_GUARD);
    }
}

struct Port {
    scheduler: Scheduler,
    contexts: [Option<Context>; CAPACITY],
    used: usize,
    dispatches: u32,
    next_tick: u32,
    uart: Option<Uart<'static, Blocking>>,
    uart_irqs: u32,
}

static PORT: ProCpu<Port> = ProCpu(UnsafeCell::new(Port {
    scheduler: Scheduler::new(), contexts: [const { None }; CAPACITY], used: 0,
    dispatches: 0, next_tick: 0, uart: None, uart_irqs: 0,
}));
static STACKS: ProCpu<StackArena> = ProCpu(UnsafeCell::new(StackArena([0; STACK_WORDS])));

fn masked<T>(f: impl FnOnce() -> T) -> T {
    let ps: u32;
    unsafe { asm!("rsil {0}, 15", out(reg) ps, options(nostack)) };
    let result = f();
    unsafe { asm!("wsr.ps {0}", "rsync", in(reg) ps, options(nostack)) };
    result
}

fn with_port<T>(f: impl FnOnce(&mut Port) -> T) -> T {
    masked(|| unsafe { f(&mut *PORT.0.get()) })
}

pub fn cycles() -> u32 {
    timer::get_cycle_count()
}

fn dispatch() {
    unsafe { interrupt::set(SOFTWARE0) };
}

fn resume_after(thread: Thread, previous: u32) {
    while !with_port(|p| p.dispatches != previous && p.scheduler.running() == Some(thread)) {
        core::hint::spin_loop();
    }
}

pub extern "C" fn idle() -> ! {
    loop {
        unsafe { asm!("waiti 0", options(nostack)) };
    }
}

extern "C" fn enter(entry: Entry) -> ! {
    entry()
}

pub fn spawn(entry: Entry, bytes: usize, priority: u8) -> Thread {
    with_port(|p| {
        assert!(p.scheduler.running().is_none() && bytes >= 512 && bytes % 16 == 0);
        let end = p.used + bytes / 4;
        assert!(end <= STACK_WORDS);
        let bottom = unsafe { (&raw mut (*STACKS.0.get()).0).cast::<u32>().add(p.used) };
        let top = unsafe { bottom.add(bytes / 4) };
        // Leave an exclusive upper bound and reserve a window spill area.
        let sp = unsafe { top.sub(4) };
        unsafe {
            bottom.write_volatile(STACK_GUARD);
            sp.sub(3).write(sp as u32);
        }
        let frame = TrapFrame {
            PC: enter as usize as u32, PS: WINDOWED_CALL4,
            A1: sp as u32, A6: entry as usize as u32, ..Default::default()
        };
        let id = p.scheduler.vacant(priority).unwrap();
        p.scheduler.add(id, sp.addr(), bottom.addr(), top.addr(), priority);
        p.contexts[id.index()] = Some(Context { frame, bottom: bottom.addr(), top: top.addr() });
        p.used = end;
        id
    })
}

#[esp_hal::ram]
#[unsafe(export_name = "Software0")]
extern "C" fn reschedule(_: u32, trapped: &mut TrapFrame) {
    unsafe { interrupt::clear(SOFTWARE0) };
    with_port(|p| {
        if let Some(old) = p.scheduler.running() {
            let ctx = p.contexts[old.index()].as_mut().unwrap();
            ctx.check(trapped);
            ctx.frame = *trapped;
        }
        let sp = p.scheduler.switch(trapped.A1 as usize);
        let next = p.scheduler.running().unwrap();
        let ctx = p.contexts[next.index()].as_ref().unwrap();
        ctx.check(&ctx.frame);
        assert_eq!(sp, ctx.frame.A1 as usize);
        *trapped = ctx.frame;
        p.dispatches = p.dispatches.wrapping_add(1);
    });
}

#[esp_hal::ram]
#[unsafe(export_name = "Timer0")]
extern "C" fn tick(_: u32, _: &mut TrapFrame) {
    with_port(|p| {
        let count = cycles().wrapping_sub(p.next_tick) / TICK_CYCLES + 1;
        assert!(count <= 16);
        p.next_tick = p.next_tick.wrapping_add(count * TICK_CYCLES);
        timer::set_ccompare0(p.next_tick);
        for _ in 0..count {
            p.scheduler.advance_tick();
        }
        if p.scheduler.needs_switch() {
            dispatch();
        }
    });
}

pub fn start(uart: Uart<'static, Blocking>) -> ! {
    let prid: u32;
    unsafe { asm!("rsr.prid {0}", out(reg) prid, options(nostack)) };
    assert!(prid & (1 << 13) == 0 && Clocks::get().cpu_clock.to_Hz() == CPU_HZ);
    spawn(idle, 1024, IDLE_PRIORITY);
    with_port(|p| {
        p.uart.insert(uart).set_interrupt_handler(uart0_tx_done);
        p.next_tick = cycles().wrapping_add(TICK_CYCLES);
        timer::set_ccompare0(p.next_tick);
        unsafe { interrupt::enable_mask(TIMER0 | SOFTWARE0) };
        dispatch();
    });
    idle()
}

pub fn notify(thread: Thread) {
    with_port(|p| {
        p.scheduler.notify_thread(thread, None).unwrap();
        if p.scheduler.needs_switch() {
            dispatch();
        }
    });
}

pub fn take_notification() {
    let blocked = with_port(|p| p.scheduler.take_notification().map(|thread| {
        dispatch();
        (thread, p.dispatches)
    }));
    if let Some((thread, mark)) = blocked {
        resume_after(thread, mark);
        assert_eq!(with_port(|p| p.scheduler.delivery(thread)), Some(0));
    }
}

#[allow(dead_code)] // The compiled model replay uses fixed priority and notifications.
pub fn handoff(recipient: Thread) -> bool {
    let caller = with_port(|p| {
        let current = p.scheduler.running().unwrap();
        p.scheduler.offer_handoff(recipient).then(|| {
            dispatch();
            (current, p.dispatches)
        })
    });
    if let Some((current, mark)) = caller {
        resume_after(current, mark);
    }
    caller.is_some()
}

pub fn transmit(frame: &[u8; 8]) -> [u32; 2] {
    let (thread, mark, started) = with_port(|p| {
        let uart = p.uart.as_mut().unwrap();
        uart.flush().unwrap();
        uart.clear_interrupts(UartInterrupt::TxDone.into());
        let started = cycles();
        assert_eq!(uart.write_bytes(frame).unwrap(), frame.len());
        let thread = p.scheduler.wait(UART, Some(20));
        uart.listen(UartInterrupt::TxDone);
        dispatch();
        (thread, p.dispatches, started)
    });
    resume_after(thread, mark);
    let completed = with_port(|p| p.scheduler.delivery(thread)).expect("UART transmit timeout");
    [started, completed]
}

pub fn drain_console() {
    let start = cycles();
    let mut idle_since = start;
    loop {
        let now = cycles();
        if !with_port(|p| p.uart.as_mut().unwrap().flush().is_ok()) {
            idle_since = now;
        } else if now.wrapping_sub(idle_since) >= 100 * CYCLES_PER_US {
            return;
        }
        assert!(cycles().wrapping_sub(start) < CPU_HZ / 20);
    }
}

pub fn uart_interrupts() -> u32 {
    with_port(|p| p.uart_irqs)
}

#[esp_hal::handler]
fn uart0_tx_done() {
    with_port(|p| {
        let uart = p.uart.as_mut().unwrap();
        if uart.interrupts().contains(UartInterrupt::TxDone) {
            let completed = cycles();
            uart.unlisten(UartInterrupt::TxDone);
            uart.clear_interrupts(UartInterrupt::TxDone.into());
            assert!(p.scheduler.deliver(UART, completed));
            p.uart_irqs += 1;
            if p.scheduler.needs_switch() {
                dispatch();
            }
        }
    });
}
