#![no_std]
#![no_main]

extern crate alloc;

use core::cell::{Cell, RefCell};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU32, Ordering::SeqCst};
use cortex_m::{asm, interrupt::{self, Mutex}, peripheral::{DWT, scb::SystemHandler, syst::SystClkSource}};
use cortex_m_rt::{entry, exception, ExceptionFrame};
use hepha_kernel::{self as kernel, Semaphore, Thread};
use stm32f4xx_hal::{pac, prelude::*, serial::{Serial, Tx, config::Config}};

mod allocator;
mod kernel_checks;
#[cfg(meldrt_wamr)]
mod wasm;
#[cfg(meldrt_wamr)]
mod wasm_checks;

const MAGIC: u32 = 0x48455033;
const DONE: u32 = 0x444f4e45;
const HEADER: usize = 8;
const FIELDS: usize = 11;
const SEEDS: u32 = 8;
const MODES: u32 = if cfg!(meldrt_wamr) { 4 } else { 2 };
const RECORDS: usize = (SEEDS * MODES) as usize;

#[used]
#[unsafe(no_mangle)]
static HEPHA_KERNEL_WITNESS: [AtomicU32; HEADER + RECORDS * FIELDS] =
    [const { AtomicU32::new(0) }; HEADER + RECORDS * FIELDS];

static ROUND: AtomicU32 = AtomicU32::new(0);
static TX: Mutex<RefCell<Option<Tx<pac::USART2, u8>>>> = Mutex::new(RefCell::new(None));

static INFER: Semaphore = Semaphore::new(0, 1);
static SEND: Semaphore = Semaphore::new(0, 1);
static FINISHED: Semaphore = Semaphore::new(0, 2);
static SENDER: Mutex<Cell<Option<Thread>>> = Mutex::new(Cell::new(None));

unsafe extern "C" {
    fn classify(seed: u32) -> u32;
    fn refine(seed: u32) -> u32;
}

fn header(index: usize, value: u32) {
    HEPHA_KERNEL_WITNESS[index].store(value, SeqCst);
}

fn put(round: u32, index: usize, value: u32) {
    HEPHA_KERNEL_WITNESS[HEADER + round as usize * FIELDS + index].store(value, SeqCst);
}

fn elapsed(round: u32) -> u32 {
    let begin = HEPHA_KERNEL_WITNESS[HEADER + round as usize * FIELDS + 3].load(SeqCst);
    DWT::cycle_count().wrapping_sub(begin)
}

fn infer_native(stage: u32, seed: u32) -> u32 {
    unsafe { if stage == 0 { classify(seed) } else { refine(seed) } }
}

extern "C" fn inference() -> ! {
    let sender = interrupt::free(|cs| SENDER.borrow(cs).get()).expect("sender thread registered");
    #[cfg(meldrt_wamr)]
    let mut runtime = wasm::Runtime::take().expect("initialize WAMR");
    #[cfg(meldrt_wamr)]
    let mut guest = {
        let checks = wasm_checks::run(&mut runtime);
        header(5, checks);
        assert_eq!(checks, wasm_checks::PASSED);
        runtime.load(wasm_checks::MODEL).expect("load the inference guest")
    };
    #[cfg(meldrt_wamr)]
    let mut infer = |mode, stage, seed| {
        if mode >= 2 {
            let (name, fuel) = if stage == 0 {
                (c"classify", wasm_checks::FIRST_FUEL)
            } else {
                (c"refine", wasm_checks::REFINE_FUEL)
            };
            guest.call(name, &[seed], fuel).expect("invoke the inference guest")
        } else {
            infer_native(stage, seed)
        }
    };
    #[cfg(not(meldrt_wamr))]
    let infer = |_, stage, seed| infer_native(stage, seed);
    assert!(FINISHED.give()); // Initialization and isolation checks precede timing.
    loop {
        INFER.take();
        let round = ROUND.load(SeqCst);
        let mode = round / SEEDS;
        let seed = round % SEEDS + 1;
        put(round, 4, elapsed(round));
        let first = infer(mode, 0, seed);
        let follow_up = first & 0x7fff_ffff < 2000;
        put(round, 9, first);
        put(round, 5, elapsed(round));
        let handoff = mode % 2 == 1 && follow_up && kernel::handoff(sender);
        if follow_up {
            put(round, 10, infer(mode, 1, seed));
        }
        put(round, 2, u32::from(handoff));
        put(round, 6, elapsed(round));
        assert!(FINISHED.give());
    }
}

extern "C" fn sender() -> ! {
    let mut uart = interrupt::free(|cs| TX.borrow(cs).borrow_mut().take()).expect("configured UART");
    loop {
        SEND.take();
        let round = ROUND.load(SeqCst);
        put(round, 7, elapsed(round));
        let frame = [0xa5, 0x5a, round as u8, (round as u8) ^ 0xff, 1, 2, 3, 4];
        for byte in frame {
            uart.bwrite_all(&[byte]).unwrap();
        }
        uart.bflush().unwrap(); // Include the final stop bit.
        put(round, 8, elapsed(round));
        assert!(FINISHED.give());
    }
}

extern "C" fn supervisor() -> ! {
    kernel_checks::run();
    let sender = kernel::spawn(sender, 2048, 13).expect("UART thread slot");
    interrupt::free(|cs| SENDER.borrow(cs).set(Some(sender)));
    kernel::spawn(inference, 8192, 12).expect("inference thread slot");
    FINISHED.take();
    for round in 0..RECORDS as u32 {
        ROUND.store(round, SeqCst);
        put(round, 0, round / SEEDS);
        put(round, 1, round % SEEDS + 1);
        interrupt::free(|_| {
            put(round, 3, DWT::cycle_count());
            assert!(INFER.give());
            assert!(SEND.give());
        });
        FINISHED.take();
        FINISHED.take();
        header(4, round + 1);
    }
    header(1, DONE);
    loop {
        asm::wfi();
    }
}

#[exception]
fn SysTick() {
    kernel::tick();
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
    let uart = Serial::tx(dp.USART2, pins.pa2, cfg, &clocks).unwrap();
    interrupt::free(|cs| TX.borrow(cs).borrow_mut().replace(uart));
    allocator::init_heap();
    let mut tick = cp.SYST;
    tick.set_clock_source(SystClkSource::Core);
    tick.set_reload(clocks.sysclk().to_Hz() / 1000 - 1);
    tick.clear_current();
    tick.enable_interrupt();
    tick.enable_counter();
    kernel::spawn(supervisor, 3072, 4).expect("supervisor thread slot");
    kernel::start();
}

// WAMR's native-stack check is evaluated only by the inference task.
#[cfg(meldrt_wamr)]
#[unsafe(no_mangle)]
extern "C" fn meldrt_wamr_stack_bottom() -> usize {
    kernel::current_stack_bottom()
}

#[cfg(meldrt_wamr)]
#[unsafe(no_mangle)]
extern "C" fn meldrt_wamr_tick_ms() -> u32 {
    kernel::uptime_ticks()
}
