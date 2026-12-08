//! Reproduce the recorded HAR/ASC and 50 Hz UART workload on the Rust kernel.

#![no_std]
#![no_main]
extern crate alloc;

use core::{
    cell::RefCell,
    panic::PanicInfo,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};
use cortex_m::{
    asm, interrupt::{self as cm_irq, Mutex},
    peripheral::{NVIC, scb::SystemHandler, syst::SystClkSource},
};
use cortex_m_rt::{ExceptionFrame, entry, exception};
use hepha_kernel::{self as kernel, Mailbox, Thread, trace::{self, Kind}};
use stm32f4xx_hal::{pac::{self, interrupt}, prelude::*, serial::{Serial, Tx, config::Config}};

mod allocator;
#[cfg(feature = "sensor-flash")]
mod engine_heap;
#[cfg(feature = "sensor-stages")]
mod sensor_stages;

const HZ: u32 = 168_000_000;
const MODELS: usize = 5;
const FRAMES: usize = 100;
const FRAME_PERIOD: u32 = 20_000;
const HORIZON: u32 = 2_000_000;
const REQUEST_MAGIC: u32 = 0x4853_5251;
const CAPTURE_MAGIC: u32 = 0x4853_5231;
const HEADER: usize = 13;
const MODEL_WORDS: usize = 13;
const FRAME_WORDS: usize = 3;
const HISTORY: u32 = 13;
#[cfg(not(feature = "sensor-stages"))]
const TX_HISTORY: u32 = 15;
const WITH_STAGES: bool = cfg!(feature = "sensor-stages");

const fn frame_offset() -> usize {
    HEADER + MODEL_WORDS * MODELS
}

const fn stage_offset() -> usize {
    frame_offset() + FRAME_WORDS * FRAMES
}

const STAGE_WORDS: usize = if WITH_STAGES { MODELS * 7 * 3 } else { 0 };
const VECTOR_ADDRESS: u32 = if cfg!(feature = "sensor-flash") { 0x0800_0000 } else { 0x2000_0000 };

#[derive(Clone, Copy)]
struct Release {
    due: u32,
    kind: u32,
    source: u32,
    offset: usize,
    hash: u32,
}

include!(concat!(env!("OUT_DIR"), "/releases.rs"));

const TENSOR_IMAGE: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/recorded-inputs.bin"));
#[repr(align(16))]
struct Aligned([u8; TENSOR_IMAGE.len()]);
static TENSORS: Aligned = Aligned(*include_bytes!(concat!(env!("OUT_DIR"), "/recorded-inputs.bin")));

unsafe extern "C" {
    fn models_init(mode: u32) -> u32;
    fn recorded_quantization_matches(scale: f32, zero: i32) -> i32;
    fn replay_window(kind: u32, tensor: *const u8, result: *mut [u32; 16]);
}

#[used]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".uninit.sensor_request")]
static HEPHA_SENSOR_REQUEST: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];

#[used]
#[unsafe(no_mangle)]
static HEPHA_SENSOR_WITNESS: [AtomicU32; stage_offset() + STAGE_WORDS] =
    [const { AtomicU32::new(0) }; stage_offset() + STAGE_WORDS];

struct Releases {
    jobs: &'static [Release],
    model_threads: [Thread; 2],
    tx_thread: Thread,
    cursor: usize,
    next_frame: usize,
    with_uart: bool,
    pending: [Option<usize>; 2],
    focus: u32,
}

static LOAD: Mutex<RefCell<Option<Releases>>> = Mutex::new(RefCell::new(None));
static UART: Mutex<RefCell<Option<Tx<pac::USART2, u8>>>> = Mutex::new(RefCell::new(None));
static FRAMES_PENDING: Mailbox = Mailbox::new();

fn header(index: usize, value: u32) {
    HEPHA_SENSOR_WITNESS[index].store(value, Relaxed);
}

fn row(index: usize) -> &'static [AtomicU32] {
    &HEPHA_SENSOR_WITNESS[HEADER + MODEL_WORDS * index..][..MODEL_WORDS]
}

// The boot code owns the timer configuration. Only TIM2's handler and the
// supervisor arm compare events, with interrupts masked during setup.
const TIM2_BASE: usize = 0x4000_0000;

fn read(register: usize) -> u32 {
    unsafe { (register as *const u32).read_volatile() }
}

fn write(register: usize, value: u32) {
    unsafe { (register as *mut u32).write_volatile(value) };
}

fn now() -> u32 {
    read(TIM2_BASE + 0x24)
}

fn arm(load: &Releases) {
    let model = load.jobs.get(load.cursor).map_or(u32::MAX, |job| job.due);
    let frame = if load.with_uart && load.next_frame < FRAMES {
        (load.next_frame as u32 + 1) * FRAME_PERIOD
    } else {
        u32::MAX
    };
    let next = model.min(frame);
    write(TIM2_BASE + 0x0c, 0);
    if next != u32::MAX {
        write(TIM2_BASE + 0x34, next);
        write(TIM2_BASE + 0x10, !2);
        write(TIM2_BASE + 0x0c, 2);
        assert!(now() < next);
    }
}

#[interrupt]
fn TIM2() {
    let due = read(TIM2_BASE + 0x34);
    let focus = cm_irq::free(|cs| LOAD.borrow(cs).borrow().as_ref().unwrap().focus);
    if due >= focus - 40_000 && HEPHA_SENSOR_WITNESS[12].load(Relaxed) == 0 {
        header(12, now());
        trace::start();
    }
    if due >= focus + 80_000 {
        trace::stop();
    }
    trace::irq(16 + pac::Interrupt::TIM2 as u32, || {
        let entered = now();
        write(TIM2_BASE + 0x10, !2);
        cm_irq::free(|cs| {
            let mut state = LOAD.borrow(cs).borrow_mut();
            let load = state.as_mut().unwrap();
            while let Some(job) = load.jobs.get(load.cursor).filter(|job| job.due == due) {
                let kind = (job.kind - 1) as usize;
                let worker = load.model_threads[kind];
                let slot = &mut load.pending[kind];
                assert!(slot.replace(load.cursor).is_none(), "recorded model window overflow");
                row(load.cursor)[0].store(entered, Relaxed);
                #[cfg(feature = "sensor-stages")]
                sensor_stages::release(worker, kind, load.cursor, job.source);
                if !WITH_STAGES {
                    trace::task(Kind::Release, worker, load.cursor as u32 + 1);
                }
                load.cursor += 1;
                kernel::notify(worker).unwrap();
            }
            if load.with_uart && load.next_frame < FRAMES
                && (load.next_frame as u32 + 1) * FRAME_PERIOD == due
            {
                let seq = load.next_frame as u32;
                trace::task(Kind::Release, load.tx_thread, seq + 101);
                assert!(FRAMES_PENDING.send(seq), "50 Hz serial queue overflow");
                load.next_frame += 1;
            }
            arm(load);
        });
    });
}

extern "C" fn infer() -> ! {
    infer_windows(WITH_STAGES.then_some(1))
}

#[cfg(feature = "sensor-stages")]
extern "C" fn motion() -> ! {
    infer_windows(Some(0))
}

fn infer_windows(kind_filter: Option<usize>) -> ! {
    let worker = kernel::current_thread().unwrap();
    loop {
        kernel::take_notification();
        while let Some((index, job, mask, chosen)) = cm_irq::free(|cs| {
            let mut state = LOAD.borrow(cs).borrow_mut();
            let load = state.as_mut().unwrap();
            // The archived history policy selects HAR first when both are pending.
            let mask = u32::from(load.pending[0].is_some()) | (u32::from(load.pending[1].is_some()) << 1);
            let chosen = kind_filter.or_else(|| load.pending.iter().position(Option::is_some))?;
            let index = load.pending[chosen].take()?;
            Some((index, load.jobs[index], mask, now()))
        }) {
            let mut capture = [0u32; 16];
            #[cfg(feature = "sensor-stages")]
            sensor_stages::begin(job.kind as usize - 1);
            if !WITH_STAGES {
                trace::task(Kind::StageBegin, worker, index as u32 + 1);
            }
            // Both model instances are initialized before timing. This worker
            // alone calls the C++ adapter. The frozen tensor ranges are checked
            // at build time and the adapter writes the corresponding C record.
            unsafe { replay_window(job.kind, TENSORS.0[job.offset..].as_ptr(), &mut capture) };
            if !WITH_STAGES {
                trace::task(Kind::StageEnd, worker, index as u32 + 1);
            }
            let (fields, outputs) = if job.kind == 1 { (&capture[..9], 5) } else { (&capture[9..], 3) };
            assert_eq!((fields[2], fields[3]), (1, job.hash));
            let values = [chosen, fields[0], fields[1], job.kind, job.source, job.hash, mask];
            for (word, value) in row(index)[1..].iter().zip(values) {
                word.store(value, Relaxed);
            }
            // The witness keeps all scores, including the five HAR FP32 words.
            for (word, &value) in row(index)[8..].iter().zip(&fields[4..4 + outputs]) {
                word.store(value, Relaxed);
            }
            #[cfg(feature = "sensor-stages")]
            sensor_stages::finish(job.kind as usize - 1);
            if !WITH_STAGES {
                trace::task(Kind::Finish, worker, index as u32 + 1);
            }
            HEPHA_SENSOR_WITNESS[5].fetch_add(1, Relaxed);
        }
    }
}

extern "C" fn send() -> ! {
    // Sole USART2 owner. This workload uses the archived polling service.
    let _uart = cm_irq::free(|cs| UART.borrow(cs).borrow_mut().take()).unwrap();
    let worker = kernel::current_thread().unwrap();
    loop {
        let seq = FRAMES_PENDING.receive();
        let release = (seq + 1) * FRAME_PERIOD;
        let started = now();
        let mut bytes = [0u8; 16];
        for (field, word) in bytes[..12].chunks_exact_mut(4).zip([0x3146_5053u32, seq, release]) {
            field.copy_from_slice(&word.to_le_bytes());
        }
        let digest = bytes[..12].iter().fold(2_166_136_261u32, |acc, &byte| {
            (acc ^ u32::from(byte)).wrapping_mul(16_777_619)
        });
        bytes[12..].copy_from_slice(&digest.to_le_bytes());
        trace::wire(Kind::WireStart, 16);
        for byte in bytes {
            while read(0x4000_4400) & (1 << 7) == 0 {}
            write(0x4000_4404, u32::from(byte));
        }
        while read(0x4000_4400) & (1 << 6) == 0 {}
        let completed = now();
        trace::wire(Kind::WireComplete, 0);
        trace::task(Kind::Finish, worker, seq + 101);
        let offset = frame_offset() + FRAME_WORDS * seq as usize;
        for (word, value) in HEPHA_SENSOR_WITNESS[offset..].iter().zip([started, completed, digest]) {
            word.store(value, Relaxed);
        }
        HEPHA_SENSOR_WITNESS[6].fetch_add(1, Relaxed);
    }
}

extern "C" fn supervise() -> ! {
    let segment = HEPHA_SENSOR_WITNESS[3].load(Relaxed) as usize;
    let mode = HEPHA_SENSOR_WITNESS[4].load(Relaxed);
    let jobs = SEGMENTS[segment];
    let with_uart = mode != HISTORY;
    let done = if with_uart { FRAMES } else { 0 };
    #[cfg(not(feature = "sensor-stages"))]
    let model_threads = [kernel::spawn(infer, 8192, 3).unwrap(); 2];
    #[cfg(feature = "sensor-stages")]
    let model_threads = {
        let (har, asc) = if mode == sensor_stages::MOTION_FIRST { (3, 4) } else { (4, 3) };
        [kernel::spawn(motion, 4096, har).unwrap(), kernel::spawn(infer, 4096, asc).unwrap()]
    };
    let tx_thread = kernel::spawn(send, 2048, 2).unwrap();
    cm_irq::free(|cs| {
        LOAD.borrow(cs).replace(Some(Releases {
            jobs, model_threads, tx_thread, cursor: 0, next_frame: 0,
            with_uart, pending: [None; 2], focus: FOCUS[segment],
        }));
        arm(LOAD.borrow(cs).borrow().as_ref().unwrap());
        unsafe { NVIC::unmask(pac::Interrupt::TIM2) };
        write(TIM2_BASE, 1);
    });
    loop {
        kernel::sleep(10);
        let end = now();
        assert!(end <= HORIZON + 250_000, "recorded workload did not drain");
        if end >= HORIZON && HEPHA_SENSOR_WITNESS[5].load(Relaxed) as usize == jobs.len()
            && HEPHA_SENSOR_WITNESS[6].load(Relaxed) as usize == done
        {
            trace::stop();
            header(9, end);
            stop(0x444f_4e45);
        }
    }
}

#[entry]
fn boot() -> ! {
    cm_irq::disable();
    trace::initialize();
    let [magic, segment, mode, id] = HEPHA_SENSOR_REQUEST.each_ref().map(|word| word.load(Relaxed));
    assert_eq!(magic, REQUEST_MAGIC);
    assert!(segment < 2);
    #[cfg(not(feature = "sensor-stages"))]
    assert!(mode == HISTORY || mode == TX_HISTORY);
    #[cfg(feature = "sensor-stages")]
    sensor_stages::configure(mode);
    header(0, CAPTURE_MAGIC);
    header(3, segment);
    header(4, mode);
    header(8, id);
    let dp = pac::Peripherals::take().unwrap();
    let mut cp = cortex_m::Peripherals::take().unwrap();
    let clocks = dp.RCC.constrain().cfgr.sysclk(168.MHz()).pclk1(42.MHz()).freeze();
    assert_eq!(clocks.sysclk().to_Hz(), HZ);
    assert_eq!(clocks.pclk1().to_Hz(), 42_000_000);
    header(2, clocks.sysclk().to_Hz());
    cp.DCB.enable_trace();
    cp.DWT.enable_cycle_counter();
    // The loader keeps the vector table at the image's linked address.
    unsafe {
        cp.SCB.vtor.write(VECTOR_ADDRESS);
        cp.SCB.set_priority(SystemHandler::PendSV, 0xff);
        cp.SCB.set_priority(SystemHandler::SysTick, 0xe0);
        cp.NVIC.set_priority(pac::Interrupt::TIM2, 0x60);
    }
    write(0x4002_3840, read(0x4002_3840) | 1);
    let _ = read(0x4002_3840);
    write(TIM2_BASE, 0);
    write(TIM2_BASE + 0x0c, 0);
    write(TIM2_BASE + 0x28, 83);
    write(TIM2_BASE + 0x2c, u32::MAX);
    write(TIM2_BASE + 0x14, 1);
    write(TIM2_BASE + 0x10, 0);
    let pins = dp.GPIOA.split();
    let cfg = Config::default().baudrate(115_200.bps());
    let tx = Serial::tx(dp.USART2, pins.pa2, cfg, &clocks).unwrap();
    header(10, read(0x4000_4408));
    header(11, read(TIM2_BASE + 0x28));
    cm_irq::free(|cs| UART.borrow(cs).replace(Some(tx)));
    // The archived adapter receives its original model bytes and quantization.
    unsafe {
        assert_eq!(models_init(6), 0);
        assert_eq!(recorded_quantization_matches(ASC_SCALE, ASC_ZERO), 1);
    }
    allocator::init_heap();
    cp.SYST.set_clock_source(SystClkSource::Core);
    cp.SYST.set_reload(HZ / 1000 - 1);
    cp.SYST.clear_current();
    cp.SYST.enable_interrupt();
    cp.SYST.enable_counter();
    kernel::spawn(supervise, 2048, 5).unwrap();
    kernel::start();
}

#[exception]
fn SysTick() {
    kernel::tick();
}

#[exception]
unsafe fn HardFault(frame: &ExceptionFrame) -> ! {
    header(7, frame.pc());
    stop(0x4641_554c)
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    header(7, info.location().map_or(0, |location| location.line()));
    stop(0x5041_4e49)
}

fn stop(status: u32) -> ! {
    cm_irq::disable();
    header(1, status);
    asm::bkpt();
    loop {
        asm::wfi();
    }
}
