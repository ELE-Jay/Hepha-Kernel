#![no_std]
#![no_main]
#![allow(warnings)] // Keep the pinned upstream kernel's diagnostic policy.

extern crate alloc;

use alloc::{boxed::Box, sync::Arc};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU32, Ordering::SeqCst};
use cortex_m::{asm, peripheral::{DWT, scb::SystemHandler}};
use cortex_m_rt::{entry, exception, ExceptionFrame};
use lazy_static::lazy_static;
use spin::Mutex;
use stm32f4xx_hal::{pac, prelude::*, serial::{Serial, Tx, config::Config}};

// Suppress upstream QEMU semihosting on the real board.
macro_rules! hprintln { ($($tt:tt)*) => { () }; }
macro_rules! hprint { ($($tt:tt)*) => { () }; }

mod joint;
mod rtthread_rt;
#[cfg(meldrt_wamr)]
mod wasm;
#[cfg(meldrt_wamr)]
mod wasm_checks;

use rtthread_rt::hardware::{rt_interrupt_enter, rt_interrupt_leave};
use rtthread_rt::ipc::{Semaphore, rt_sem_new, rt_sem_release, rt_sem_wait};
use rtthread_rt::rtdef::{RT_EOK, ThreadState};
use rtthread_rt::thread::{
    init_idle, insert_thread, rt_schedule_lock, rt_schedule_start, rt_schedule_unlock,
    rt_thread_create, rt_thread_startup,
};

const MAGIC: u32 = 0x48455032;
const DONE: u32 = 0x444f4e45;
const HEADER: usize = 8;
const FIELDS: usize = 11;
const SEEDS: u32 = 8;
const MODES: u32 = if cfg!(meldrt_wamr) { 4 } else { 2 };
const RECORDS: usize = (SEEDS * MODES) as usize;

#[used]
#[unsafe(no_mangle)]
static HEPHA_WITNESS: [AtomicU32; HEADER + RECORDS * FIELDS] =
    [const { AtomicU32::new(0) }; HEADER + RECORDS * FIELDS];

static ROUND: AtomicU32 = AtomicU32::new(0);
static TX: Mutex<Option<Tx<pac::USART2, u8>>> = Mutex::new(None);

lazy_static! {
    static ref INFER: Arc<Semaphore> = rt_sem_new("infer");
    static ref SEND: Arc<Semaphore> = rt_sem_new("send");
    static ref FINISHED: Arc<Semaphore> = rt_sem_new("finished");
}

unsafe extern "C" {
    fn classify(seed: u32) -> u32;
    fn refine(seed: u32) -> u32;
}

fn header(index: usize, value: u32) {
    HEPHA_WITNESS[index].store(value, SeqCst);
}

fn put(round: u32, index: usize, value: u32) {
    HEPHA_WITNESS[HEADER + round as usize * FIELDS + index].store(value, SeqCst);
}

fn elapsed(round: u32) -> u32 {
    let begin = HEPHA_WITNESS[HEADER + round as usize * FIELDS + 3].load(SeqCst);
    DWT::cycle_count().wrapping_sub(begin)
}

fn take(gate: &Arc<Semaphore>) {
    assert_eq!(rt_sem_wait(gate.clone()), RT_EOK);
}

fn give(gate: &Arc<Semaphore>) {
    assert_eq!(rt_sem_release(gate.clone()), RT_EOK);
}

extern "C" fn inference(_: usize) -> ! {
    #[cfg(meldrt_wamr)]
    let mut runtime = wasm::Runtime::take().expect("initialize WAMR");
    #[cfg(meldrt_wamr)]
    let mut guest = {
        let checks = wasm_checks::run(&mut runtime);
        header(5, checks);
        assert_eq!(checks, wasm_checks::PASSED);
        runtime.load(wasm_checks::MODEL).expect("load the inference guest")
    };
    let mut infer = |mode, stage, seed| {
        #[cfg(meldrt_wamr)]
        if mode >= 2 {
            let (name, fuel) = if stage == 0 {
                (c"classify", wasm_checks::FIRST_FUEL)
            } else {
                (c"refine", wasm_checks::REFINE_FUEL)
            };
            return guest.call(name, &[seed], fuel).expect("invoke the inference guest");
        }
        unsafe {
            if stage == 0 { classify(seed) } else { refine(seed) }
        }
    };
    give(&FINISHED); // Initialization and isolation checks are outside the timed jobs.
    loop {
        take(&INFER);
        let round = ROUND.load(SeqCst);
        let mode = round / SEEDS;
        let seed = round % SEEDS + 1;
        put(round, 4, elapsed(round));
        let first = infer(mode, 0, seed);
        let follow_up = first & 0x7fff_ffff < 2000;
        put(round, 9, first);
        put(round, 5, elapsed(round));
        let handoff = joint::checkpoint(mode % 2 == 1 && follow_up);
        if follow_up {
            put(round, 10, infer(mode, 1, seed));
        }
        put(round, 2, u32::from(handoff));
        put(round, 6, elapsed(round));
        give(&FINISHED);
    }
}

extern "C" fn sender(_: usize) -> ! {
    loop {
        take(&SEND);
        let round = ROUND.load(SeqCst);
        put(round, 7, elapsed(round));
        let frame = [0xa5, 0x5a, round as u8, (round as u8) ^ 0xff, 1, 2, 3, 4];
        {
            let mut uart = TX.lock();
            let uart = uart.as_mut().unwrap();
            for byte in frame {
                uart.bwrite_all(&[byte]).unwrap();
            }
            uart.bflush().unwrap(); // Include the final stop bit.
        }
        put(round, 8, elapsed(round));
        give(&FINISHED);
    }
}

fn kernel_checks() {
    use rtthread_rt::timer::{clock::rt_tick_get, timer::{RtTimer, rt_timer_start}};

    // Exercise the board kernel allocator independently of the WAMR pool.
    let value = Box::new(AtomicU32::new(7));
    let addr = value.as_ref() as *const AtomicU32 as usize;
    assert!((0x1000_0000..0x1000_8000).contains(&addr));
    assert_eq!(value.load(SeqCst), 7);
    drop(value);
    header(7, 1);

    // Block on a native semaphore and wake from the real SysTick timer path.
    let start = rt_tick_get();
    let callback = Box::new(|| give(&FINISHED));
    let timer = RtTimer::new("check", 0, 0, Some(callback), 2, 0);
    rt_timer_start(Arc::new(Mutex::new(timer)));
    take(&FINISHED);
    assert!(rt_tick_get().wrapping_sub(start) >= 2);
    header(7, 3);
}

extern "C" fn supervisor(_: usize) -> ! {
    kernel_checks();
    let a = rt_thread_create("inference", inference as usize, 8192, 12, 200);
    let b = rt_thread_create("uart", sender as usize, 2048, 13, 200);
    rt_thread_startup(a.clone());
    rt_thread_startup(b.clone());
    joint::install(a, b);
    take(&FINISHED);
    for round in 0..RECORDS as u32 {
        ROUND.store(round, SeqCst);
        put(round, 0, round / SEEDS);
        put(round, 1, round % SEEDS + 1);
        rt_schedule_lock();
        put(round, 3, DWT::cycle_count());
        give(&INFER);
        give(&SEND);
        rt_schedule_unlock();
        take(&FINISHED);
        take(&FINISHED);
        header(4, round + 1);
    }
    header(1, DONE);
    loop {
        asm::wfi();
    }
}

#[exception]
fn SysTick() {
    rt_interrupt_enter();
    rtthread_rt::timer::clock::rt_tick_increase();
    rt_interrupt_leave();
}

#[exception]
unsafe fn HardFault(frame: &ExceptionFrame) -> ! {
    header(6, frame.pc());
    stop(0x4641_554c)
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    header(6, info.location().map_or(0, |location| location.line()));
    stop(0x5041_4e49)
}

fn stop(reason: u32) -> ! {
    cortex_m::interrupt::disable();
    header(1, reason);
    loop {
        asm::wfi();
    }
}

#[entry]
fn start() -> ! {
    cortex_m::interrupt::disable();
    header(0, MAGIC);
    header(3, MODES);
    let dp = pac::Peripherals::take().unwrap();
    let mut cp = cortex_m::Peripherals::take().unwrap();
    let clocks = dp.RCC.constrain().cfgr.sysclk(84.MHz()).pclk1(42.MHz()).freeze();
    header(2, clocks.sysclk().to_Hz());
    cp.DCB.enable_trace();
    cp.DWT.enable_cycle_counter();
    // PendSV must run after every other interrupt exits.
    unsafe {
        cp.SCB.set_priority(SystemHandler::PendSV, 0xff);
        cp.SCB.set_priority(SystemHandler::SysTick, 0x80);
    }
    let pins = dp.GPIOA.split();
    let cfg = Config::default().baudrate(115_200.bps());
    *TX.lock() = Some(Serial::tx(dp.USART2, pins.pa2, cfg, &clocks).unwrap());
    rtthread_rt::mem::allocator::init_heap();
    rtthread_rt::timer::timer::rt_system_timer_init(cp.SYST, &clocks);
    init_idle();
    let main = rt_thread_create("supervisor", supervisor as usize, 2048, 4, 200);
    main.inner.exclusive_access().stat = ThreadState::Ready;
    insert_thread(main);
    rt_schedule_start();
    stop(0x5354_4f50)
}

// WAMR's native-stack check is evaluated only by the inference task.
#[cfg(meldrt_wamr)]
#[unsafe(no_mangle)]
extern "C" fn meldrt_wamr_stack_bottom() -> usize {
    rtthread_rt::thread::rt_thread_self()
        .map_or(0, |thread| thread.inner.exclusive_access().kernel_stack.bottom())
}

#[cfg(meldrt_wamr)]
#[unsafe(no_mangle)]
extern "C" fn meldrt_wamr_tick_ms() -> u32 {
    rtthread_rt::timer::clock::rt_tick_get()
}
