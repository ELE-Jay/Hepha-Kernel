//! Original NNoM MNIST and periodic USART replay on Hepha.

#![no_std]
#![no_main]
extern crate alloc;

use core::{cell::RefCell, panic::PanicInfo, sync::atomic::{AtomicU32, Ordering::Relaxed}};
use cortex_m::{asm, interrupt::{self as cm_irq, Mutex},
               peripheral::{NVIC, scb::SystemHandler, syst::SystClkSource}};
use cortex_m_rt::{entry, exception, ExceptionFrame};
use hepha_kernel::{self as kernel, Mailbox, Thread, trace::{self, Kind}};
use stm32f4xx_hal::{pac::{self, interrupt}, prelude::*, serial::{Config, Serial, Tx}};

mod allocator;
mod engine_heap;

const TIM: usize = 0x4000_0000;
const PERIOD: u32 = 20_000;
const REPORTS: usize = 8;
const HEADER: usize = 14;

unsafe extern "C" {
    fn vision_init(workers: u32) -> i32;
    fn vision_run(worker: u32, image: u32, output: *mut [u32; 3]) -> i32;
    fn vision_allocated() -> usize;
}

#[used]
#[unsafe(no_mangle)]
#[unsafe(link_section = ".uninit.vision_request")]
static HEPHA_SENSOR_REQUEST: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];
#[used]
#[unsafe(no_mangle)]
static HEPHA_SENSOR_WITNESS: [AtomicU32; HEADER + REPORTS * 3] =
    [const { AtomicU32::new(0) }; HEADER + REPORTS * 3];

static MODEL: Mutex<RefCell<Option<Thread>>> = Mutex::new(RefCell::new(None));
static UART: Mutex<RefCell<Option<(Thread, Tx<pac::USART2, u8>)>>> = Mutex::new(RefCell::new(None));
static UART_OWNER: Mutex<RefCell<Option<Thread>>> = Mutex::new(RefCell::new(None));
static PENDING: Mailbox = Mailbox::new();
static NEXT_FRAME: AtomicU32 = AtomicU32::new(0);

fn put(offset: usize, value: u32) {
    HEPHA_SENSOR_WITNESS[offset].store(value, Relaxed);
}

fn get(offset: usize) -> u32 {
    HEPHA_SENSOR_WITNESS[offset].load(Relaxed)
}

fn reg(address: usize) -> u32 {
    unsafe { (address as *const u32).read_volatile() }
}

fn write(address: usize, value: u32) {
    unsafe { (address as *mut u32).write_volatile(value) }
}

fn now() -> u32 {
    reg(TIM + 0x24)
}

#[interrupt]
fn TIM2() {
    trace::irq(16 + pac::Interrupt::TIM2 as u32, || {
        let compare = reg(TIM + 0x34);
        write(TIM + 0x10, !2);
        if compare == 4000 {
            let worker = cm_irq::free(|cs| MODEL.borrow(cs).borrow().unwrap());
            trace::task(Kind::Release, worker, 1);
            kernel::notify(worker).unwrap();
        } else {
            let seq = NEXT_FRAME.fetch_add(1, Relaxed);
            assert_eq!(compare, (seq + 1) * PERIOD);
            let sender = cm_irq::free(|cs| UART_OWNER.borrow(cs).borrow().unwrap());
            trace::task(Kind::Release, sender, 101 + seq);
            assert!(PENDING.send(seq));
        }
        let next = NEXT_FRAME.load(Relaxed);
        if get(3) == 1 && next < REPORTS as u32 {
            write(TIM + 0x34, (next + 1) * PERIOD);
        } else {
            write(TIM + 0x0c, 0);
        }
    });
}

extern "C" fn inference() -> ! {
    kernel::take_notification();
    let worker = kernel::current_thread().unwrap();
    let mut result = [0u32; 3];
    trace::task(Kind::StageBegin, worker, 0);
    put(5, now());
    // This one worker owns the initialized NNoM graph and its workspace.
    unsafe { assert_eq!(vision_run(0, get(2), &mut result), 0) };
    put(6, result[0]);
    put(7, result[1]);
    put(8, result[2]);
    put(9, now());
    trace::task(Kind::StageEnd, worker, 0);
    trace::task(Kind::Finish, worker, 1);
    loop {
        kernel::take_notification();
    }
}

fn frame(mode: u32, seq: u32) -> ([u8; 16], u32) {
    let payload = (0x51c4a93 ^ (mode * 0x487 + seq * 0x107)) & 0xfffffff;
    let digits = b"0123456789abcdef";
    let mut raw = *b"PKT 000 0000000\n";
    raw[4] = digits[mode as usize];
    raw[5] = digits[((seq >> 4) & 15) as usize];
    raw[6] = digits[(seq & 15) as usize];
    for i in 0..7 {
        raw[8 + i] = digits[((payload >> (24 - 4 * i)) & 15) as usize];
    }
    (raw, payload)
}

extern "C" fn sender() -> ! {
    let (worker, _uart) = cm_irq::free(|cs| UART.borrow(cs).borrow_mut().take().unwrap());
    loop {
        let seq = PENDING.receive();
        let offset = HEADER + seq as usize * 3;
        put(offset, now());
        let (data, payload) = frame(get(3), seq);
        trace::wire(Kind::WireStart, data.len() as u32);
        for byte in data {
            while reg(0x4000_4400) & (1 << 7) == 0 {}
            write(0x4000_4404, u32::from(byte));
        }
        while reg(0x4000_4400) & (1 << 6) == 0 {}
        put(offset + 1, now());
        put(offset + 2, payload);
        trace::wire(Kind::WireComplete, 0);
        trace::task(Kind::Finish, worker, 101 + seq);
        HEPHA_SENSOR_WITNESS[10].fetch_add(1, Relaxed);
    }
}

extern "C" fn control() -> ! {
    trace::start();
    write(TIM + 0x34, 4000);
    write(TIM + 0x10, 0);
    write(TIM + 0x0c, 2);
    // TIM2's source has been initialized and is owned by this harness.
    unsafe { NVIC::unmask(pac::Interrupt::TIM2) };
    write(TIM, 1);
    loop {
        kernel::sleep(10);
        let elapsed = now();
        assert!(elapsed <= 1_500_000);
        if get(9) != 0 && get(10) == get(3) * REPORTS as u32 {
            put(11, elapsed);
            stop(0x444f_4e45);
        }
    }
}

#[entry]
fn boot() -> ! {
    cm_irq::disable();
    #[cfg(feature = "vision-sram")]
    {
        trace::initialize();
        engine_heap::initialize();
    }
    let [magic, image, mode, id] = HEPHA_SENSOR_REQUEST.each_ref().map(|word| word.load(Relaxed));
    assert!(magic == 0x48535251 && matches!(image, 2 | 9) && mode <= 1);
    put(0, 0x4856_5231);
    put(2, image);
    put(3, mode);
    put(4, id);
    let dp = pac::Peripherals::take().unwrap();
    let mut cp = cortex_m::Peripherals::take().unwrap();
    let clocks = dp.RCC.constrain().cfgr.sysclk(168.MHz()).pclk1(42.MHz()).freeze();
    assert_eq!(clocks.sysclk().to_Hz(), 168_000_000);
    cp.DCB.enable_trace();
    cp.DWT.enable_cycle_counter();
    unsafe {
        #[cfg(feature = "vision-sram")]
        cp.SCB.vtor.write(0x2000_0000);
        cp.SCB.set_priority(SystemHandler::PendSV, 0xff);
        cp.SCB.set_priority(SystemHandler::SysTick, 0xe0);
        cp.NVIC.set_priority(pac::Interrupt::TIM2, 0x60);
    }
    write(0x4002_3840, reg(0x4002_3840) | 1);
    let _ = reg(0x4002_3840);
    write(TIM, 0);
    write(TIM + 0x0c, 0);
    write(TIM + 0x28, 83);
    write(TIM + 0x2c, u32::MAX);
    write(TIM + 0x14, 1);
    write(TIM + 0x10, 0);
    let pins = dp.GPIOA.split();
    let tx = Serial::tx(dp.USART2, pins.pa2, Config::default().baudrate(115_200.bps()), &clocks).unwrap();
    put(13, reg(0x4000_4408));
    // The archived adapter and runtime initialize before starting the timer.
    unsafe {
        assert_eq!(vision_init(1), 0);
        put(12, vision_allocated() as u32);
    }
    allocator::init_heap();
    let serial = kernel::spawn(sender, 2048, 2).unwrap();
    let model = kernel::spawn(inference, 4608, 3).unwrap();
    cm_irq::free(|cs| {
        MODEL.borrow(cs).replace(Some(model));
        UART_OWNER.borrow(cs).replace(Some(serial));
        UART.borrow(cs).replace(Some((serial, tx)));
    });
    kernel::spawn(control, 2048, 5).unwrap();
    cp.SYST.set_clock_source(SystClkSource::Core);
    cp.SYST.set_reload(168_000 - 1);
    cp.SYST.clear_current();
    cp.SYST.enable_interrupt();
    cp.SYST.enable_counter();
    kernel::start();
}

#[exception]
fn SysTick() {
    kernel::tick();
}

#[exception]
unsafe fn HardFault(frame: &ExceptionFrame) -> ! {
    put(12, frame.pc());
    stop(0x4641_554c)
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    put(12, info.location().map_or(0, |s| s.line()));
    stop(0x5041_4e49)
}

fn stop(status: u32) -> ! {
    cm_irq::disable();
    trace::stop();
    put(1, status);
    asm::bkpt();
    loop {
        asm::wfi();
    }
}
