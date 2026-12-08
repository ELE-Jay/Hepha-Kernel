//! Same-image control and stage-aware scheduling on the STM32F407.

#![no_std]
#![no_main]

extern crate alloc;

use core::cell::{Cell, RefCell};
use core::hint::black_box;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
use cortex_m::{
    asm, interrupt::{self, Mutex},
    peripheral::{DWT, scb::SystemHandler, syst::SystClkSource},
};
use cortex_m_rt::{ExceptionFrame, entry, exception};
use hepha_kernel::{self as kernel, Mailbox, Thread, coordination as co, trace};
use stm32f4xx_hal::{pac, prelude::*, serial::{Serial, config::Config}};

mod allocator;
mod model;
mod uart_dma;

const HZ: u32 = 84_000_000;
const BAUD: u32 = 115_200;
const HZ_PER_US: u32 = HZ / 1_000_000;
const INFER_DEADLINE: u32 = 6000 * HZ_PER_US;
const SEND_DEADLINE: u32 = 1000 * HZ_PER_US;
const TRIALS: u32 = 16;
const HEADER: usize = 6;
const WORDS: usize = 9;

#[used]
#[unsafe(no_mangle)]
static HEPHA_SCHEDULE_WITNESS: [AtomicU32; HEADER + TRIALS as usize * WORDS] =
    [const { AtomicU32::new(0) }; HEADER + TRIALS as usize * WORDS];

static INFER: Mailbox = Mailbox::new();
static SEND: Mailbox = Mailbox::new();
static SUPERVISOR: Mutex<Cell<Option<Thread>>> = Mutex::new(Cell::new(None));
static JOBS: Mutex<Cell<Option<[co::Ticket; 2]>>> = Mutex::new(Cell::new(None));
static TX: Mutex<RefCell<Option<uart_dma::TxDma>>> = Mutex::new(RefCell::new(None));

fn result(trial: u32, field: usize, value: u32) {
    HEPHA_SCHEDULE_WITNESS[HEADER + trial as usize * WORDS + field].store(value, Relaxed);
}

fn signal_done() {
    let supervisor = interrupt::free(|cs| SUPERVISOR.borrow(cs).get()).unwrap();
    kernel::notify(supervisor).unwrap();
}

fn ticket(index: usize) -> co::Ticket {
    interrupt::free(|cs| JOBS.borrow(cs).get().unwrap()[index])
}

fn evaluate(ticket: co::Ticket, stage: u16, seed: u32, calculate: fn(u32) -> u32) -> (u32, u32) {
    co::begin(ticket, stage).unwrap();
    co::operator(ticket, stage, true).unwrap();
    let start = DWT::cycle_count();
    // Keep both the input and result dependencies inside the DWT window.
    let output = black_box(calculate(black_box(seed)));
    let elapsed = DWT::cycle_count().wrapping_sub(start);
    co::operator(ticket, stage, false).unwrap();
    (output, elapsed)
}

extern "C" fn inference() -> ! {
    loop {
        let trial = INFER.receive();
        let seed = trial / 2 + 1;
        let job = ticket(0);
        let (first, cost) = evaluate(job, 0, seed, model::classify);
        let follow_up = first & 0x7fff_ffff < 2000;
        let remaining = if follow_up { cost.saturating_mul(64).min(INFER_DEADLINE) } else { 0 };
        result(trial, 0, first);
        result(trial, 2, remaining);
        let phase = co::checkpoint(job, co::Progress {
            stage: 0, completed_units: 1, remaining_cpu_cycles: remaining,
            pending_result_bytes: 0, boundary: co::Boundary::MayHandoff,
        }).unwrap();
        result(trial, 3, u32::from(phase.handed_to.is_some()));
        result(trial, 7, phase.observed_cycles);
        if follow_up {
            let (tail, _) = evaluate(job, 1, seed, model::refine);
            result(trial, 1, tail);
            co::checkpoint(job, co::Progress {
                stage: 1, completed_units: 65, remaining_cpu_cycles: 0,
                pending_result_bytes: 0, boundary: co::Boundary::KeepRunning,
            }).unwrap();
        }
        co::finish(job).unwrap();
        signal_done();
    }
}

extern "C" fn sender() -> ! {
    let mut uart = interrupt::free(|cs| TX.borrow(cs).borrow_mut().take()).unwrap();
    loop {
        let trial = SEND.receive();
        let job = ticket(1);
        co::begin(job, 0).unwrap();
        let id = trial as u8;
        let bytes = [0xa5, 0x5a, id, !id, 1, 2, 3, 4];
        co::queue_uart(bytes.len() as u16);
        let tx = uart.send(&bytes);
        result(trial, 4, tx.start);
        result(trial, 5, tx.dma_done);
        result(trial, 6, tx.wire_done);
        co::checkpoint(job, co::Progress {
            stage: 0, completed_units: 1, remaining_cpu_cycles: 0,
            pending_result_bytes: 0, boundary: co::Boundary::KeepRunning,
        }).unwrap();
        co::finish(job).unwrap();
        signal_done();
    }
}

extern "C" fn supervisor() -> ! {
    interrupt::free(|cs| SUPERVISOR.borrow(cs).set(kernel::current_thread()));
    let infer = kernel::spawn(inference, 4096, 12).unwrap();
    let send = kernel::spawn(sender, 2048, 13).unwrap();
    // Both workers enter their normal mailbox wait before the first release.
    kernel::sleep(1);
    trace::start();
    for trial in 0..TRIALS {
        let seed = trial / 2 + 1;
        let aware = ((trial ^ (trial / 2)) & 1) == 1;
        let policy = if aware { co::Policy::StageAware } else { co::Policy::Fixed };
        let report = co::release(infer, co::Request {
            id: trial * 2 + 1,
            work: co::Work::Inference { model: 1, instance: seed as u16 },
            deadline_cycles: INFER_DEADLINE,
            cpu_budget_cycles: INFER_DEADLINE,
            result_bytes: 0, depends_on: None, policy,
        }).unwrap();
        let wire = co::release(send, co::Request {
            id: trial * 2 + 2, work: co::Work::Service,
            deadline_cycles: SEND_DEADLINE,
            cpu_budget_cycles: 30 * HZ_PER_US,
            result_bytes: 8, depends_on: None, policy,
        }).unwrap();
        interrupt::free(|cs| JOBS.borrow(cs).set(Some([report, wire])));
        result(trial, 8, u32::from(aware));
        assert!(INFER.send(trial));
        assert!(SEND.send(trial));
        kernel::take_notification();
        kernel::take_notification();
        HEPHA_SCHEDULE_WITNESS[3].store(trial + 1, Relaxed);
    }
    trace::stop();
    HEPHA_SCHEDULE_WITNESS[1].store(0x444f_4e45, Relaxed);
    loop {
        asm::wfi();
    }
}

#[exception]
fn SysTick() {
    trace::irq(15, kernel::tick);
}

#[exception]
unsafe fn HardFault(frame: &ExceptionFrame) -> ! {
    HEPHA_SCHEDULE_WITNESS[4].store(frame.pc(), Relaxed);
    stop(0x4641_554c)
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    HEPHA_SCHEDULE_WITNESS[4].store(info.location().map_or(0, |source| source.line()), Relaxed);
    stop(0x5041_4e49)
}

fn stop(status: u32) -> ! {
    interrupt::disable();
    trace::stop();
    HEPHA_SCHEDULE_WITNESS[1].store(status, Relaxed);
    loop {
        asm::wfi();
    }
}

#[entry]
fn start() -> ! {
    interrupt::disable();
    HEPHA_SCHEDULE_WITNESS[0].store(0x4853_4331, Relaxed);
    HEPHA_SCHEDULE_WITNESS[5].store(BAUD, Relaxed);
    let dp = pac::Peripherals::take().unwrap();
    let mut cp = cortex_m::Peripherals::take().unwrap();
    let clocks = dp.RCC.constrain().cfgr.sysclk(84.MHz()).pclk1(42.MHz()).freeze();
    HEPHA_SCHEDULE_WITNESS[2].store(clocks.sysclk().to_Hz(), Relaxed);
    cp.DCB.enable_trace();
    cp.DWT.enable_cycle_counter();
    // PendSV must run after all interrupt handlers have returned.
    unsafe {
        cp.SCB.set_priority(SystemHandler::PendSV, 0xff);
        cp.SCB.set_priority(SystemHandler::SysTick, 0x80);
    }
    let pins = dp.GPIOA.split();
    let cfg = Config::default().baudrate(BAUD.bps());
    let uart = Serial::tx(dp.USART2, pins.pa2, cfg, &clocks).unwrap();
    interrupt::free(|cs| TX.borrow(cs).borrow_mut().replace(uart_dma::TxDma::new(uart, dp.DMA1)));
    allocator::init_heap();
    co::configure(co::Platform {
        cycles_per_tick: HZ / 1000,
        cycles_per_uart_byte: (HZ * 10).div_ceil(BAUD),
        handoff_cost_cycles: 20 * HZ_PER_US,
        maximum_handoff_ticks: 2,
    });
    let mut tick = cp.SYST;
    tick.set_clock_source(SystClkSource::Core);
    tick.set_reload(HZ / 1000 - 1);
    tick.clear_current();
    tick.enable_interrupt();
    tick.enable_counter();
    kernel::spawn(supervisor, 3072, 4).unwrap();
    kernel::start();
}
