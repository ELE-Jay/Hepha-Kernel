#![no_std]
#![no_main]

use core::{cell::{Cell, RefCell}, panic::PanicInfo, sync::atomic::{AtomicU32, Ordering::SeqCst}};
use cortex_m::{asm, interrupt::{self, Mutex}, peripheral::{DWT, scb::SystemHandler, syst::SystClkSource}};
use cortex_m_rt::{entry, exception, ExceptionFrame};
use hepha_kernel::{self as kernel, Mailbox, Semaphore, Thread};
use stm32f4xx_hal::{pac, prelude::*, serial::{Serial, config::Config}};

#[path = "src/acoustic.rs"]
mod acoustic;
mod allocator;
#[path = "src/mnist.rs"]
mod mnist;
mod uart_dma;

use acoustic::{Layer, Network};

const MAGIC: u32 = 0x544d4c31;
const DONE: u32 = 0x444f4e45;
const HEADER: usize = 8;
const FIELDS: usize = 8;
const COUNT: usize = mnist::INPUTS as usize + acoustic::INPUTS;
const ASC_NETWORK: Network = include!(concat!(env!("OUT_DIR"), "/asc-network.rs"));
const ASC_INPUTS: &[u8; acoustic::INPUT_BYTES * acoustic::INPUTS] =
    include_bytes!(concat!(env!("OUT_DIR"), "/asc-inputs.bin"));
const MNIST_WEIGHTS: &[u8; mnist::WEIGHTS_BYTES] =
    include_bytes!(concat!(env!("OUT_DIR"), "/mnist-weights.bin"));
const MNIST_IMAGES: &[u8; mnist::IMAGES_BYTES] =
    include_bytes!(concat!(env!("OUT_DIR"), "/mnist-images.bin"));

static mut VISUAL_WORK: mnist::Workspace = mnist::Workspace::new();
static mut ACOUSTIC_WORK: acoustic::Workspace = acoustic::Workspace::new();
static SUPERVISOR: Mutex<Cell<Option<Thread>>> = Mutex::new(Cell::new(None));
static TX: Mutex<RefCell<Option<uart_dma::TxDma>>> = Mutex::new(RefCell::new(None));
static PENDING: Mailbox = Mailbox::new();
static CAPACITY: Semaphore = Semaphore::new(8, 8);
static ORIGIN: AtomicU32 = AtomicU32::new(0);

#[used]
#[unsafe(no_mangle)]
static HEPHA_TINYML_WITNESS: [AtomicU32; HEADER + COUNT * FIELDS] =
    [const { AtomicU32::new(0) }; HEADER + COUNT * FIELDS];

fn elapsed() -> u32 {
    DWT::cycle_count().wrapping_sub(ORIGIN.load(SeqCst))
}

fn supervisor_handle() -> Thread {
    interrupt::free(|cs| SUPERVISOR.borrow(cs).get()).unwrap()
}

fn record(slot: usize) -> &'static [AtomicU32] {
    &HEPHA_TINYML_WITNESS[HEADER + slot * FIELDS..][..FIELDS]
}

fn publish(slot: usize, output: [u32; 3], started: u32) {
    let completed = elapsed();
    for (word, value) in record(slot).iter().zip([output[0], output[1], output[2], started, completed]) {
        word.store(value, SeqCst);
    }
    CAPACITY.take();
    assert!(PENDING.send(slot as u32));
    kernel::yield_now();
}

extern "C" fn visual() -> ! {
    // Each model worker exclusively owns its workspace for this firmware run.
    let work = unsafe { &mut *(&raw mut VISUAL_WORK) };
    for index in 0..mnist::INPUTS {
        let start = elapsed();
        let result = work.predict(MNIST_WEIGHTS, MNIST_IMAGES, index).unwrap();
        publish(index as usize, [result.label, result.digest, result.margin], start);
    }
    kernel::notify(supervisor_handle()).unwrap();
    kernel::finish_current()
}

extern "C" fn acoustic() -> ! {
    let work = unsafe { &mut *(&raw mut ACOUSTIC_WORK) };
    for (index, input) in ASC_INPUTS.chunks_exact(acoustic::INPUT_BYTES).enumerate() {
        let start = elapsed();
        let scores = work.predict(&ASC_NETWORK, input.try_into().unwrap());
        let maximum = *scores.iter().max().unwrap();
        let label = scores.iter().position(|&score| score == maximum).unwrap();
        let runner_up = scores.iter().enumerate().filter(|&(i, _)| i != label)
            .map(|(_, &score)| score).max().unwrap();
        let digest = scores.into_iter().fold(2_166_136_261u32, |acc, score| {
            (acc ^ u32::from(score as u8)).wrapping_mul(16_777_619)
        });
        let margin = (i32::from(maximum) - i32::from(runner_up)) as u32;
        publish(mnist::INPUTS as usize + index, [label as u32, digest, margin], start);
    }
    kernel::notify(supervisor_handle()).unwrap();
    kernel::finish_current()
}

extern "C" fn sender() -> ! {
    let mut uart = interrupt::free(|cs| TX.borrow(cs).borrow_mut().take()).unwrap();
    let mut received = 0u64;
    for count in 1..=COUNT {
        let slot = PENDING.receive() as usize;
        assert!(slot < COUNT && received & (1u64 << slot) == 0);
        received |= 1u64 << slot;
        assert!(CAPACITY.give());
        let entry = record(slot);
        let mut frame = [0xa9, 0x5a, slot as u8, 4, 0, 0, 0, 0];
        frame[4..].copy_from_slice(&entry[1].load(SeqCst).to_le_bytes());
        let finish = uart.send(&frame);
        let origin = ORIGIN.load(SeqCst);
        for (word, stamp) in entry[5..].iter().zip([finish.start, finish.dma_done, finish.wire_done]) {
            word.store(stamp.wrapping_sub(origin), SeqCst);
        }
        HEPHA_TINYML_WITNESS[3].store(count as u32, SeqCst);
    }
    kernel::notify(supervisor_handle()).unwrap();
    kernel::finish_current()
}

extern "C" fn supervisor() -> ! {
    interrupt::free(|cs| SUPERVISOR.borrow(cs).set(kernel::current_thread()));
    ORIGIN.store(DWT::cycle_count(), SeqCst);
    kernel::spawn(sender, 2048, 10).unwrap();
    kernel::spawn(visual, 4096, 12).unwrap();
    kernel::spawn(acoustic, 4096, 12).unwrap();
    for _ in 0..3 {
        kernel::take_notification();
    }
    HEPHA_TINYML_WITNESS[1].store(DONE, SeqCst);
    loop {
        asm::wfi();
    }
}

#[entry]
fn start() -> ! {
    interrupt::disable();
    HEPHA_TINYML_WITNESS[0].store(MAGIC, SeqCst);
    HEPHA_TINYML_WITNESS[4].store(mnist::INPUTS, SeqCst);
    HEPHA_TINYML_WITNESS[5].store(acoustic::INPUTS as u32, SeqCst);
    let dp = pac::Peripherals::take().unwrap();
    let mut cp = cortex_m::Peripherals::take().unwrap();
    let clocks = dp.RCC.constrain().cfgr.sysclk(84.MHz()).pclk1(42.MHz()).freeze();
    HEPHA_TINYML_WITNESS[2].store(clocks.sysclk().to_Hz(), SeqCst);
    cp.DCB.enable_trace();
    cp.DWT.enable_cycle_counter();
    unsafe {
        cp.SCB.set_priority(SystemHandler::PendSV, 0xff);
        cp.SCB.set_priority(SystemHandler::SysTick, 0x80);
    }
    let pins = dp.GPIOA.split();
    let cfg = Config::default().baudrate(115_200.bps());
    let uart = Serial::tx(dp.USART2, pins.pa2, cfg, &clocks).unwrap();
    interrupt::free(|cs| TX.borrow(cs).borrow_mut().replace(uart_dma::TxDma::new(uart, dp.DMA1)));
    allocator::init_heap();
    cp.SYST.set_clock_source(SystClkSource::Core);
    cp.SYST.set_reload(clocks.sysclk().to_Hz() / 1000 - 1);
    cp.SYST.clear_current();
    cp.SYST.enable_interrupt();
    cp.SYST.enable_counter();
    kernel::spawn(supervisor, 3072, 4).unwrap();
    kernel::start()
}

#[exception]
fn SysTick() {
    kernel::tick();
}

#[exception]
unsafe fn HardFault(frame: &ExceptionFrame) -> ! {
    stop(0x4641_554c, frame.pc());
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    stop(0x5041_4e49, info.location().map_or(0, |location| location.line()));
}

fn stop(reason: u32, context: u32) -> ! {
    interrupt::disable();
    HEPHA_TINYML_WITNESS[6].store(context, SeqCst);
    HEPHA_TINYML_WITNESS[1].store(reason, SeqCst);
    loop {
        asm::wfi();
    }
}
