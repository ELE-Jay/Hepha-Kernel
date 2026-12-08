//! Two native inference threads and timer-released communication.

#![no_std]
#![no_main]

use core::{cell::{Cell, RefCell}, hint::black_box, panic::PanicInfo,
           sync::atomic::{AtomicU32, Ordering::Relaxed}};
use cortex_m::{asm, interrupt::{self, Mutex}, peripheral::{DWT, scb::SystemHandler, syst::SystClkSource}};
use cortex_m_rt::{ExceptionFrame, entry, exception};
use hepha_kernel::{self as kernel, Mailbox, Thread, coordination as co, trace,
                   inference::{Continuation, Plan, Quality, Status}};
use stm32f4xx_hal::{pac, prelude::*, serial::{Serial, config::Config}};

mod allocator;
mod uart_dma;
#[cfg(feature = "phase2-resources")]
#[path = "phase2_resources.rs"]
mod resources;
#[cfg(feature = "phase3-protected")]
#[path = "phase3_protected.rs"]
mod protected;
#[allow(dead_code)]
#[path = "src/mnist.rs"]
mod mnist;

const HZ: u32 = 168_000_000;
const BAUD: u32 = 115_200;
const K: u32 = HZ / 1000;
const IMAGE_DUE: u32 = 250 * K;
const FINAL_UNIT: u16 = if cfg!(feature = "phase3-fine") { mnist::FINE_FINAL_UNIT }
                       else { mnist::FINAL_UNIT };
const UART_DUE: u32 = 20 * K;
const AI_BUDGET: u32 = 125 * K;
const PHASES: [u32; 3] = [5, 20, 35];
const CASES: usize = 6;
const WINDOWS: usize = 3*CASES;
const CAPTURED: usize = if cfg!(feature = "phase3-formal") { 3*WINDOWS } else { WINDOWS };
const PIXELS: usize = 784;
const MODEL: &[u8; mnist::WEIGHTS_BYTES] = include_bytes!(concat!(env!("OUT_DIR"), "/mnist-weights.bin"));
const HEAD: &[u8; mnist::EXIT_HEAD_BYTES] = include_bytes!(concat!(env!("OUT_DIR"), "/mnist-exit-head.bin"));
const INPUTS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/phase2-images.bin"));
const MARGIN: u32 = u32::from_le_bytes(*include_bytes!(concat!(env!("OUT_DIR"), "/phase2-margin.bin")));
const HEADER: usize = 8;
const FIELDS: usize = 24;

#[used]
#[unsafe(no_mangle)]
static HEPHA_PHASE2_UNIFIED: [AtomicU32; HEADER + CAPTURED*FIELDS] =
    [const { AtomicU32::new(0) }; HEADER + CAPTURED*FIELDS];

#[cfg(not(feature = "phase3-protected"))]
static mut MODEL_A: mnist::Workspace = mnist::Workspace::new();
static mut MODEL_B: mnist::Workspace = mnist::Workspace::new();
static MODEL_IN: [Mailbox; 2] = [const { Mailbox::new() }; 2];
static TX_IN: [Mailbox; 2] = [const { Mailbox::new() }; 2];
static TX: Mutex<RefCell<Option<uart_dma::TxDma>>> = Mutex::new(RefCell::new(None));
static JOBS: Mutex<Cell<[Option<co::Ticket>; 3]>> = Mutex::new(Cell::new([None; 3]));
static SUPERVISOR: Mutex<Cell<Option<Thread>>> = Mutex::new(Cell::new(None));

#[derive(Clone, Copy)]
struct TimerRelease {
    tick: u32,
    trial: usize,
    worker: Thread,
    sender: usize,
}

static TIMER: Mutex<Cell<Option<TimerRelease>>> = Mutex::new(Cell::new(None));

fn row(trial: usize) -> &'static [AtomicU32] {
    #[cfg(feature = "phase2-resources")]
    if let Some(scratch) = resources::scratch() {
        return scratch;
    }
    &HEPHA_PHASE2_UNIFIED[HEADER + trial*FIELDS..][..FIELDS]
}

fn mode(trial: usize) -> usize {
    if cfg!(feature = "phase3-formal") { 2 } else { (trial + trial/3) % 3 }
}

fn case(trial: usize) -> usize { (trial % WINDOWS) / 3 }

fn image_a_gated(trial: usize) -> bool {
    !cfg!(any(feature = "phase3-protected", feature = "phase3-formal")) || case(trial) != CASES-1
}

fn ticket(slot: usize) -> co::Ticket {
    interrupt::free(|cs| JOBS.borrow(cs).get()[slot].unwrap())
}

fn report_done() {
    let supervisor = interrupt::free(|cs| SUPERVISOR.borrow(cs).get().unwrap());
    kernel::notify(supervisor).unwrap();
}

#[cfg(not(feature = "phase3-protected"))]
extern "C" fn image_a() -> ! {
    // Each native worker is the sole borrower of its own activation workspace.
    classify(unsafe { &mut *(&raw mut MODEL_A) }, 0)
}

extern "C" fn image_b() -> ! {
    classify(unsafe { &mut *(&raw mut MODEL_B) }, 1)
}

fn classify(work: &mut mnist::Workspace, worker: usize) -> ! {
    loop {
        let trial = MODEL_IN[worker].receive() as usize;
        let sample = case(trial) + worker;
        let ticket = ticket(worker);
        let started = DWT::cycle_count();
        let mut cursor = work.prepare(black_box(INPUTS[sample*PIXELS..][..PIXELS].try_into().unwrap()));
        let mut model_cycles = 0;
        let mut suspension_count = 0;
        let mut longest = 0;
        let result = loop {
            let stage = cursor.completed();
            co::begin(ticket, stage).unwrap();
            let output = if cfg!(feature = "phase3-fine") {
                black_box(black_box(&mut *work).step_fine(MODEL, &mut cursor))
            } else {
                black_box(black_box(&mut *work).step(MODEL, &mut cursor))
            };
            let candidate = (worker == 0 && image_a_gated(trial) && cursor.completed() == mnist::EARLY_UNIT)
                .then(|| black_box(mnist::early_prediction(&work.exit_features(), HEAD)));
            let point = co::inference_checkpoint(ticket, co::Progress {
                stage, completed_units: cursor.completed(),
                remaining_cpu_cycles: if output.is_some() { 0 } else {
                    AI_BUDGET.saturating_sub(model_cycles)
                },
                pending_result_bytes: 0, boundary: co::Boundary::KeepRunning,
            }, candidate.as_ref().map(|p| p.margin)).unwrap();
            longest = longest.max(point.measurement.observed_cycles);
            model_cycles = point.elapsed_cycles;
            match point.status {
                Status::EarlyExited => break candidate.unwrap(),
                Status::Completed => break output.unwrap(),
                Status::Refining => {}
                _ => panic!("inference exceeded its registered deadline"),
            }
            if mode(trial) == 2 {
                let cont = Continuation { completed_units: cursor.completed(),
                    activation_bytes: size_of::<mnist::Workspace>() as u16 };
                if let Some(leased) = co::consider_suspension(ticket, cont).unwrap() {
                    assert_eq!(co::resume(leased.token, cont), Ok(Status::Refining));
                    suspension_count += 1;
                }
            }
        };
        co::finish(ticket).unwrap();
        let words = [started, DWT::cycle_count(), result.label, result.digest, result.margin,
                     u32::from(cursor.completed()), suspension_count, longest];
        for (cell, value) in row(trial)[8+worker*8..][..8].iter().zip(words) {
            cell.store(value, Relaxed);
        }
        report_done();
    }
}

extern "C" fn uart_lo() -> ! { sender(0) }
extern "C" fn uart_hi() -> ! { sender(1) }

fn sender(which: usize) -> ! {
    loop {
        let trial = TX_IN[which].receive() as usize;
        let id = trial as u32;
        let mut frame = [0; 16];
        frame[..4].copy_from_slice(&0x3146_5053u32.to_le_bytes());
        frame[4..8].copy_from_slice(&id.to_le_bytes());
        frame[8..12].copy_from_slice(&PHASES[case(trial)%PHASES.len()].to_le_bytes());
        let checksum = frame[..12].iter().fold(2166136261u32, |h, &byte| (h ^ u32::from(byte)).wrapping_mul(16777619));
        frame[12..].copy_from_slice(&checksum.to_le_bytes());
        let mut uart = interrupt::free(|cs| TX.borrow(cs).borrow_mut().take().unwrap());
        let ticket = ticket(2);
        co::begin(ticket, 0).unwrap();
        co::queue_uart(frame.len() as u16);
        let tx = uart.send(&frame);
        co::checkpoint(ticket, co::Progress {stage: 0, completed_units: 1, remaining_cpu_cycles: 0,
            pending_result_bytes: 0, boundary: co::Boundary::KeepRunning}).unwrap();
        co::finish(ticket).unwrap();
        interrupt::free(|cs| TX.borrow(cs).borrow_mut().replace(uart));
        for (cell, value) in row(trial)[5..8].iter().zip([tx.start, tx.dma_done, tx.wire_done]) {
            cell.store(value, Relaxed);
        }
        report_done();
    }
}

extern "C" fn supervisor() -> ! {
    interrupt::free(|cs| SUPERVISOR.borrow(cs).set(kernel::current_thread()));
    #[cfg(feature = "phase3-protected")]
    let first = protected::spawn();
    #[cfg(not(feature = "phase3-protected"))]
    let first = kernel::spawn(image_a, 5376, 12).unwrap();
    let models = [first, kernel::spawn(image_b, 5376, 14).unwrap()];
    let senders = [kernel::spawn(uart_lo, 2048, 13).unwrap(), kernel::spawn(uart_hi, 2048, 11).unwrap()];
    #[cfg(feature = "phase2-resources")]
    kernel::spawn(resources::sensor, 1024, 7).unwrap();
    #[cfg(feature = "phase3-protected")]
    protected::spawn_probe();
    kernel::sleep(1);
    #[cfg(feature = "phase2-resources")]
    let mut run = resources::Study::new();
    let passes = if cfg!(feature = "phase3-sustain") { 640 }
                 else if cfg!(feature = "phase3-formal") { 3 }
                 else if cfg!(feature = "phase2-resources") && !cfg!(feature = "phase3-protected") { 20 }
                 else { 1 };
    trace::start();
    for pass in 0..passes {
        for trial in 0..WINDOWS {
            let at = if cfg!(feature = "phase3-formal") { pass*WINDOWS + trial } else { trial };
            run_window(models, senders, at);
            #[cfg(feature = "phase2-resources")]
            run.observe(pass, trial, row(at));
        }
        if pass == 0 {
            trace::stop();
            #[cfg(all(feature = "phase2-resources", not(feature = "phase3-formal")))]
            resources::use_scratch();
        }
    }
    #[cfg(feature = "phase2-resources")]
    run.finish(passes);
    #[cfg(feature = "phase3-protected")]
    protected::finish();
    let header = [0x4850_554e, 0x444f_4e45, HZ, CASES as u32, MARGIN, IMAGE_DUE, UART_DUE, FIELDS as u32];
    for (cell, value) in HEPHA_PHASE2_UNIFIED.iter().zip(header) { cell.store(value, Relaxed); }
    #[cfg(feature = "phase3-sustain")]
    asm::bkpt();
    kernel::finish_current()
}

fn run_window(models: [Thread; 2], senders: [Thread; 2], trial: usize) {
    let sample = case(trial);
    let policy = if mode(trial) == 2 { co::Policy::StageAware } else { co::Policy::Fixed };
    let mut jobs = [None; 3];
    let stamp = DWT::cycle_count();
    let target = PHASES[sample%PHASES.len()];
    row(trial)[0].store(sample as u32, Relaxed);
    row(trial)[1].store(mode(trial) as u32, Relaxed);
    row(trial)[2].store(target, Relaxed);
    row(trial)[3].store(stamp, Relaxed);
    for (i, &worker) in models.iter().enumerate() {
        let gated = i == 0 && image_a_gated(trial);
        jobs[i] = Some(co::release_inference(worker, co::Request {
            id: (trial*3+i+1) as u32, work: co::Work::Inference {model: 1, instance: (sample+i) as u16},
            deadline_cycles: IMAGE_DUE, cpu_budget_cycles: AI_BUDGET,
            result_bytes: 0, depends_on: None, policy,
        }, Plan { units: FINAL_UNIT, early_exit_after: gated.then_some(mnist::EARLY_UNIT),
            quality: if gated { Quality::MinimumMargin(MARGIN) } else { Quality::Full } }).unwrap());
    }
    let sender = usize::from(mode(trial) == 1);
    let tick = kernel::uptime_ticks().wrapping_add(target);
    interrupt::free(|cs| {
        JOBS.borrow(cs).set(jobs);
        assert!(TIMER.borrow(cs).replace(Some(TimerRelease {tick, trial, worker: senders[sender], sender})).is_none());
    });
    assert!(MODEL_IN[0].send(trial as u32) && MODEL_IN[1].send(trial as u32));
    #[cfg(feature = "phase3-protected")]
    protected::collect(trial);
    for _ in 0..if cfg!(feature = "phase3-protected") { 2 } else { 3 } {
        kernel::take_notification();
    }
}

#[exception]
fn SysTick() {
    let next = kernel::uptime_ticks().wrapping_add(1);
    let pending = interrupt::free(|cs| {
        let cell = TIMER.borrow(cs);
        cell.get().filter(|x| next.wrapping_sub(x.tick) as i32 >= 0).map(|_| cell.take().unwrap())
    });
    if let Some(wake) = pending {
        trace::irq(15, || {
            kernel::tick();
            row(wake.trial)[4].store(DWT::cycle_count(), Relaxed);
            let ticket = co::release_from_interrupt(wake.worker, co::Request {
                id: (wake.trial*3+3) as u32, work: co::Work::Service, deadline_cycles: UART_DUE,
                cpu_budget_cycles: 60*(HZ/1_000_000), result_bytes: 16, depends_on: None, policy: co::Policy::Fixed,
            }).unwrap();
            interrupt::free(|cs| {
                let mut jobs = JOBS.borrow(cs).get();
                jobs[2] = Some(ticket);
                JOBS.borrow(cs).set(jobs);
            });
            assert!(TX_IN[wake.sender].send(wake.trial as u32));
            #[cfg(feature = "phase3-protected")]
            if wake.trial == 0 {
                protected::trigger_probe();
            }
        });
    } else {
        kernel::tick();
    }
}

#[entry]
fn main() -> ! {
    // Startup owns all clocks, IRQ priorities and UART/DMA channels.
    interrupt::disable();
    #[cfg(feature = "phase2-resources")]
    resources::paint_msp();
    allocator::init_heap();
    let dp = pac::Peripherals::take().unwrap();
    let mut cp = cortex_m::Peripherals::take().unwrap();
    let clocks = dp.RCC.constrain().cfgr.sysclk(168.MHz()).pclk1(42.MHz()).freeze();
    assert_eq!(clocks.sysclk().raw(), HZ);
    let pins = dp.GPIOA.split();
    let uart = Serial::tx(dp.USART2, pins.pa2, Config::default().baudrate(BAUD.bps()), &clocks).unwrap();
    interrupt::free(|cs| TX.borrow(cs).borrow_mut().replace(uart_dma::TxDma::new(uart, dp.DMA1)));
    #[cfg(feature = "phase2-resources")]
    resources::configure_adc(dp.ADC1);
    cp.DCB.enable_trace();
    cp.DWT.enable_cycle_counter();
    unsafe {
        cp.SCB.set_priority(SystemHandler::PendSV, 0xff);
        cp.SCB.set_priority(SystemHandler::SysTick, 0x80);
    }
    cp.SYST.set_clock_source(SystClkSource::Core);
    cp.SYST.set_reload(K-1);
    cp.SYST.clear_current();
    cp.SYST.enable_interrupt();
    cp.SYST.enable_counter();
    co::configure(co::Platform {cycles_per_tick: K, cycles_per_uart_byte: (HZ*10).div_ceil(BAUD),
        handoff_cost_cycles: 20*HZ/1_000_000, maximum_handoff_ticks: 3});
    kernel::spawn(supervisor, 3072, 4).unwrap();
    kernel::start()
}

#[exception]
unsafe fn HardFault(frame: &ExceptionFrame) -> ! {
    HEPHA_PHASE2_UNIFIED[1].store(frame.pc(), Relaxed);
    loop { asm::bkpt(); }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    HEPHA_PHASE2_UNIFIED[0].store(0x4641_494c, Relaxed);
    HEPHA_PHASE2_UNIFIED[1].store(info.location().map_or(0, |loc| loc.line()), Relaxed);
    loop { asm::bkpt(); }
}
