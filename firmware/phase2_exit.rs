//! Paired full and quality-gated inference on the STM32F407.

#![no_std]
#![no_main]

use core::{
    cell::Cell, hint::black_box, panic::PanicInfo,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};
use cortex_m::{asm, interrupt::{self, Mutex}, peripheral::{DWT, scb::SystemHandler, syst::SystClkSource}};
use cortex_m_rt::{ExceptionFrame, entry, exception};
use hepha_kernel::{self as kernel, Mailbox, Thread, coordination as co, inference::{Plan, Quality, Status}};
use stm32f4xx_hal::{pac, prelude::*};

mod allocator;
#[allow(dead_code)]
#[path = "src/mnist.rs"]
mod mnist;

const HZ: u32 = 168_000_000;
const DEADLINE: u32 = HZ * 3 / 4;
const PIXELS: usize = 784;
const IMAGES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/phase2-images.bin"));
const CASES: usize = IMAGES.len() / PIXELS;
const MODEL: &[u8; mnist::WEIGHTS_BYTES] = include_bytes!(concat!(env!("OUT_DIR"), "/mnist-weights.bin"));
const HEAD: &[u8; mnist::EXIT_HEAD_BYTES] = include_bytes!(concat!(env!("OUT_DIR"), "/mnist-exit-head.bin"));
const MARGIN: u32 = u32::from_le_bytes(*include_bytes!(concat!(env!("OUT_DIR"), "/phase2-margin.bin")));
const HEADER: usize = 8;
const FIELDS: usize = 12;
const RUNS: usize = 2 * CASES;
const DONE: u32 = 0x444f_4e45;

#[used]
#[unsafe(no_mangle)]
static HEPHA_PHASE2_EXIT: [AtomicU32; HEADER + RUNS * FIELDS] =
    [const { AtomicU32::new(0) }; HEADER + RUNS * FIELDS];

static mut WORK: mnist::Workspace = mnist::Workspace::new();
static INPUT: Mailbox = Mailbox::new();
static JOB: Mutex<Cell<Option<co::Ticket>>> = Mutex::new(Cell::new(None));
static SUPERVISOR: Mutex<Cell<Option<Thread>>> = Mutex::new(Cell::new(None));

fn row(trial: usize) -> &'static [AtomicU32] {
    &HEPHA_PHASE2_EXIT[HEADER + trial * FIELDS..][..FIELDS]
}

fn early_allowed(trial: usize) -> bool {
    (trial ^ (trial / 2)) & 1 == 1
}

fn checkpoint(ticket: co::Ticket, stage: u16, margin: Option<u32>) -> co::InferenceCheckpoint {
    co::inference_checkpoint(ticket, co::Progress {
        stage,
        completed_units: stage + 1,
        remaining_cpu_cycles: if stage == 0 { DEADLINE } else { 0 },
        pending_result_bytes: 0,
        boundary: co::Boundary::KeepRunning,
    }, margin).unwrap()
}

extern "C" fn classify() -> ! {
    // The model thread is the workspace's sole borrower for this reset.
    let work = unsafe { &mut *(&raw mut WORK) };
    loop {
        let trial = INPUT.receive() as usize;
        let input = trial / 2;
        let ticket = interrupt::free(|cs| JOB.borrow(cs).get().unwrap());
        let allow = early_allowed(trial);
        let started = DWT::cycle_count();
        co::begin(ticket, 0).unwrap();
        let image: &[u8; PIXELS] = IMAGES[input * PIXELS..][..PIXELS].try_into().unwrap();
        work.begin_pixels(MODEL, black_box(image));
        let early = allow.then(|| black_box(mnist::early_prediction(
            &black_box(&mut *work).exit_features(), HEAD)));
        let first = checkpoint(ticket, 0, early.as_ref().map(|p| p.margin));
        let (result, stages, execution) = match first.status {
            Status::EarlyExited => (early.unwrap(), 1, first.elapsed_cycles),
            Status::Refining => {
                co::begin(ticket, 1).unwrap();
                let output = black_box(black_box(&mut *work).finish(MODEL));
                let last = checkpoint(ticket, 1, None);
                assert_eq!(last.status, Status::Completed);
                (output, 2, last.elapsed_cycles)
            }
            _ => panic!("unexpected inference completion"),
        };
        co::finish(ticket).unwrap();
        let finished = DWT::cycle_count();
        let words = [input as u32, u32::from(allow), stages, result.label, result.digest, result.margin,
                     started, finished, first.measurement.observed_cycles, execution,
                     row(trial)[10].load(Relaxed), 1];
        for (target, value) in row(trial).iter().zip(words) {
            target.store(value, Relaxed);
        }
        let supervisor = interrupt::free(|cs| SUPERVISOR.borrow(cs).get().unwrap());
        kernel::notify(supervisor).unwrap();
    }
}

extern "C" fn supervisor() -> ! {
    assert!(CASES != 0 && IMAGES.len() % PIXELS == 0);
    interrupt::free(|cs| SUPERVISOR.borrow(cs).set(kernel::current_thread()));
    let worker = kernel::spawn(classify, 6144, 12).unwrap();
    kernel::sleep(1);
    for index in 0..RUNS {
        let quality = if early_allowed(index) { Quality::MinimumMargin(MARGIN) } else { Quality::Full };
        let request = co::Request {
            id: (index + 1) as u32, work: co::Work::Inference { model: 1, instance: (index / 2) as u16 },
            deadline_cycles: DEADLINE, cpu_budget_cycles: DEADLINE,
            result_bytes: 0, depends_on: None, policy: co::Policy::Fixed,
        };
        row(index)[10].store(DWT::cycle_count(), Relaxed);
        let ticket = co::release_inference(worker, request, Plan {
            units: 2, early_exit_after: Some(1), quality,
        }).unwrap();
        interrupt::free(|cs| JOB.borrow(cs).set(Some(ticket)));
        assert!(INPUT.send(index as u32));
        kernel::take_notification();
        assert_eq!(row(index)[11].load(Relaxed), 1);
    }
    let header = [0x4850_4532, DONE, HZ, CASES as u32, MARGIN, DEADLINE,
                  core::mem::size_of::<mnist::Workspace>() as u32, FIELDS as u32];
    for (target, value) in HEPHA_PHASE2_EXIT.iter().zip(header) {
        target.store(value, Relaxed);
    }
    kernel::finish_current();
}

#[entry]
fn main() -> ! {
    // Startup has exclusive ownership of the clocks and exception priorities.
    interrupt::disable();
    allocator::init_heap();
    let p = pac::Peripherals::take().unwrap();
    let mut cp = cortex_m::Peripherals::take().unwrap();
    let clocks = p.RCC.constrain().cfgr.sysclk(168.MHz()).pclk1(42.MHz()).freeze();
    assert_eq!(clocks.sysclk().raw(), HZ);
    cp.DCB.enable_trace();
    cp.DWT.enable_cycle_counter();
    cp.SYST.set_clock_source(SystClkSource::Core);
    cp.SYST.set_reload(HZ / 1000 - 1);
    cp.SYST.clear_current();
    unsafe {
        cp.SCB.set_priority(SystemHandler::PendSV, 0xff);
        cp.SCB.set_priority(SystemHandler::SysTick, 0x80);
    }
    cp.SYST.enable_interrupt();
    cp.SYST.enable_counter();
    co::configure(co::Platform { cycles_per_tick: HZ / 1000, cycles_per_uart_byte: 14_583,
        handoff_cost_cycles: 1700, maximum_handoff_ticks: 3 });
    kernel::spawn(supervisor, 3072, 4).unwrap();
    kernel::start()
}

#[exception]
fn SysTick() { kernel::tick(); }

#[exception]
unsafe fn HardFault(frame: &ExceptionFrame) -> ! {
    HEPHA_PHASE2_EXIT[1].store(frame.pc(), Relaxed);
    loop { asm::bkpt(); }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    HEPHA_PHASE2_EXIT[0].store(0x4641_494c, Relaxed);
    HEPHA_PHASE2_EXIT[1].store(info.location().map_or(0, |loc| loc.line()), Relaxed);
    loop { asm::bkpt(); }
}
