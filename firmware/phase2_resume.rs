//! Validate continuation across physical UART activity and native context switches.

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
#[allow(dead_code)]
#[path = "src/mnist.rs"]
mod mnist;

const HZ: u32 = 168_000_000;
const BAUD: u32 = 115_200;
const DEADLINE: u32 = HZ * 3 / 4;
const CASES: usize = 8;
const PIXELS: usize = 784;
const HEADER: usize = 8;
const FIELDS: usize = 27;
const ACTIVATIONS: u16 = size_of::<mnist::Workspace>() as u16;
const PAUSES: [u16; 3] = [12, mnist::EARLY_UNIT + 5, mnist::FINAL_UNIT - 3];
const IMAGES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/phase2-images.bin"));
const MODEL: &[u8; mnist::WEIGHTS_BYTES] = include_bytes!(concat!(env!("OUT_DIR"), "/mnist-weights.bin"));

#[used]
#[unsafe(no_mangle)]
static HEPHA_PHASE2_RESUME: [AtomicU32; HEADER + 2*CASES*FIELDS] =
    [const { AtomicU32::new(0) }; HEADER + 2*CASES*FIELDS];

static mut WORK: mnist::Workspace = mnist::Workspace::new();
static TX: Mutex<RefCell<Option<uart_dma::TxDma>>> = Mutex::new(RefCell::new(None));
static INFER: Mailbox = Mailbox::new();
static SEND: Mailbox = Mailbox::new();
static JOB: Mutex<Cell<Option<co::Ticket>>> = Mutex::new(Cell::new(None));
static SUPERVISOR: Mutex<Cell<Option<Thread>>> = Mutex::new(Cell::new(None));

fn row(trial: usize) -> &'static [AtomicU32] {
    &HEPHA_PHASE2_RESUME[HEADER + trial*FIELDS..][..FIELDS]
}

fn report_done() {
    let supervisor = interrupt::free(|cs| SUPERVISOR.borrow(cs).get().unwrap());
    kernel::notify(supervisor).unwrap();
}

extern "C" fn classify() -> ! {
    // The only inference worker owns the image and all live activation buffers.
    let work = unsafe { &mut *(&raw mut WORK) };
    loop {
        let trial = INFER.receive() as usize;
        let index = trial / 2;
        let pause = (trial ^ index) & 1 == 1;
        let ticket = interrupt::free(|cs| JOB.borrow(cs).get().unwrap());
        let start = DWT::cycle_count();
        let mut cursor = work.prepare(black_box(IMAGES[index*PIXELS..][..PIXELS].try_into().unwrap()));
        let mut resume_count = 0;
        let mut max_tile = 0;
        let mut last_saved = None;
        let (output, scores) = loop {
            let stage = cursor.completed();
            co::begin(ticket, stage).unwrap();
            let result = black_box(black_box(&mut *work).step_with_scores(MODEL, &mut cursor));
            let checkpoint = co::inference_checkpoint(ticket, co::Progress {
                stage, completed_units: cursor.completed(),
                remaining_cpu_cycles: if result.is_some() { 0 } else { DEADLINE },
                pending_result_bytes: 0, boundary: co::Boundary::KeepRunning,
            }, None).unwrap();
            max_tile = max_tile.max(checkpoint.measurement.observed_cycles);
            if let Some(prediction) = result {
                assert_eq!(checkpoint.status, Status::Completed);
                break prediction;
            }
            if let Some(slot) = PAUSES.iter().position(|&unit| cursor.completed() == unit) {
                assert!(SEND.send((trial*3+slot) as u32));
                if pause {
                    let continuation = Continuation { completed_units: cursor.completed(),
                                                      activation_bytes: ACTIVATIONS };
                    let saved = co::suspend_for_ready(ticket, continuation).unwrap().unwrap();
                    row(trial)[12+slot*4].store(saved.save_cycles, Relaxed);
                    let resume_at = DWT::cycle_count();
                    assert_eq!(co::resume(saved.token, continuation), Ok(Status::Refining));
                    row(trial)[13+slot*4].store(DWT::cycle_count().wrapping_sub(resume_at), Relaxed);
                    resume_count += 1;
                    last_saved = Some((saved.token, continuation));
                }
            }
        };
        co::finish(ticket).unwrap();
        let end = DWT::cycle_count();
        if let Some((token, continuation)) = last_saved {
            assert_eq!(co::resume(token, continuation), Err(co::Error::Stale));
        }
        let words = [index as u32, u32::from(pause), output.label, output.digest, output.margin, start, end,
                     u32::from(cursor.completed()), max_tile, resume_count, row(trial)[10].load(Relaxed), 1];
        for (cell, value) in row(trial).iter().zip(words) {
            cell.store(value, Relaxed);
        }
        let mut padded = [0; 12];
        padded[..scores.len()].copy_from_slice(&scores.map(|score| score as u8));
        for (cell, bytes) in row(trial)[24..].iter().zip(padded.chunks_exact(4)) {
            cell.store(u32::from_le_bytes(bytes.try_into().unwrap()), Relaxed);
        }
        report_done();
    }
}

extern "C" fn sender() -> ! {
    let mut uart = interrupt::free(|cs| TX.borrow(cs).borrow_mut().take().unwrap());
    loop {
        let request = SEND.receive() as usize;
        let (trial, slot) = (request / 3, request % 3);
        let bytes = [0xa5, trial as u8, slot as u8, PAUSES[slot] as u8, 0, 1, 2, 0x5a];
        co::queue_uart(bytes.len() as u16);
        let tx = uart.send(&bytes);
        row(trial)[14+slot*4].store(tx.start, Relaxed);
        row(trial)[15+slot*4].store(tx.wire_done, Relaxed);
        report_done();
    }
}

extern "C" fn supervisor() -> ! {
    interrupt::free(|cs| SUPERVISOR.borrow(cs).set(kernel::current_thread()));
    let worker = kernel::spawn(classify, 6144, 12).unwrap();
    kernel::spawn(sender, 3072, 13).unwrap();
    kernel::sleep(1);
    trace::start();
    for trial in 0..2*CASES {
        row(trial)[10].store(DWT::cycle_count(), Relaxed);
        let ticket = co::release_inference(worker, co::Request {
            id: (trial+1) as u32,
            work: co::Work::Inference { model: 1, instance: (trial/2) as u16 },
            deadline_cycles: DEADLINE, cpu_budget_cycles: DEADLINE,
            result_bytes: 0, depends_on: None, policy: co::Policy::Fixed,
        }, Plan { units: mnist::FINAL_UNIT, early_exit_after: None, quality: Quality::Full }).unwrap();
        interrupt::free(|cs| JOB.borrow(cs).set(Some(ticket)));
        assert!(INFER.send(trial as u32));
        for _ in 0..4 {
            kernel::take_notification();
        }
    }
    trace::stop();
    let header = [0x4850_5253, 0x444f_4e45, HZ, CASES as u32, u32::from(mnist::FINAL_UNIT),
                  u32::from(ACTIVATIONS), size_of::<co::ResumeToken>() as u32, FIELDS as u32];
    for (cell, value) in HEPHA_PHASE2_RESUME.iter().zip(header) {
        cell.store(value, Relaxed);
    }
    kernel::finish_current()
}

#[entry]
fn main() -> ! {
    // Startup owns all peripherals prior to dispatch.
    interrupt::disable();
    allocator::init_heap();
    let dp = pac::Peripherals::take().unwrap();
    let mut cp = cortex_m::Peripherals::take().unwrap();
    let clocks = dp.RCC.constrain().cfgr.sysclk(168.MHz()).pclk1(42.MHz()).freeze();
    assert_eq!(clocks.sysclk().raw(), HZ);
    let pins = dp.GPIOA.split();
    let uart = Serial::tx(dp.USART2, pins.pa2, Config::default().baudrate(BAUD.bps()), &clocks).unwrap();
    interrupt::free(|cs| TX.borrow(cs).borrow_mut().replace(uart_dma::TxDma::new(uart, dp.DMA1)));
    cp.DCB.enable_trace();
    cp.DWT.enable_cycle_counter();
    // PendSV is the lowest-priority exception and SysTick can request it.
    unsafe {
        cp.SCB.set_priority(SystemHandler::PendSV, 0xff);
        cp.SCB.set_priority(SystemHandler::SysTick, 0x80);
    }
    cp.SYST.set_clock_source(SystClkSource::Core);
    cp.SYST.set_reload(HZ/1000 - 1);
    cp.SYST.clear_current();
    cp.SYST.enable_interrupt();
    cp.SYST.enable_counter();
    co::configure(co::Platform { cycles_per_tick: HZ/1000, cycles_per_uart_byte: (HZ*10).div_ceil(BAUD),
        handoff_cost_cycles: 20*HZ/1_000_000, maximum_handoff_ticks: 2 });
    kernel::spawn(supervisor, 3072, 4).unwrap();
    kernel::start()
}

#[exception]
fn SysTick() { kernel::tick(); }

#[exception]
unsafe fn HardFault(frame: &ExceptionFrame) -> ! {
    HEPHA_PHASE2_RESUME[1].store(frame.pc(), Relaxed);
    loop { asm::bkpt(); }
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    HEPHA_PHASE2_RESUME[0].store(0x4641_494c, Relaxed);
    HEPHA_PHASE2_RESUME[1].store(info.location().map_or(0, |loc| loc.line()), Relaxed);
    loop { asm::bkpt(); }
}
