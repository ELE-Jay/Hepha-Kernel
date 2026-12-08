//! Measure the same request, prediction and reply through two privilege levels.

#![no_std]
#![no_main]

use core::{panic::PanicInfo, sync::atomic::{AtomicU32, Ordering::Relaxed}};
use cortex_m::{asm, interrupt, peripheral::{DWT, scb::SystemHandler, syst::SystClkSource}};
use cortex_m_rt::{ExceptionFrame, entry, exception};
use hepha_kernel::{self as kernel, Mailbox, user};
use stm32f4xx_hal::{pac, prelude::*};

mod allocator;
#[allow(dead_code)]
mod model;

const SAMPLES: usize = 64;
const HEADER: usize = 4;
static REQUEST: [Mailbox; 2] = [const { Mailbox::new() }; 2];
static REPLY: Mailbox = Mailbox::new();

#[used]
#[unsafe(no_mangle)]
static HEPHA_MPU_COST: [AtomicU32; HEADER + SAMPLES*2] =
    [const { AtomicU32::new(0) }; HEADER + SAMPLES*2];

extern "C" fn trusted() -> ! {
    loop {
        let input = REQUEST[0].receive();
        assert!(REPLY.send(model::classify(input)));
    }
}

extern "C" fn protected(_: user::Arena, _: u32) {
    loop {
        let input = user::receive(0, user::WAIT_FOREVER).unwrap();
        user::send(1, model::classify(input)).unwrap();
    }
}

extern "C" fn supervisor() -> ! {
    kernel::spawn(trusted, 2048, 12).unwrap();
    let mut config = user::Config::new(2048);
    config.mailboxes[0] = Some(user::MailboxGrant::Receive(&REQUEST[1]));
    config.mailboxes[1] = Some(user::MailboxGrant::Send(&REPLY));
    let task = user::spawn(protected, config, 12).unwrap();
    kernel::sleep(1);
    for sample in 0..SAMPLES {
        let seed = (sample % 8 + 1) as u32;
        let expected = model::classify(seed);
        let first = sample & 1;
        for arm in [first, 1 - first] {
            let start = DWT::cycle_count();
            assert!(REQUEST[arm].send(seed));
            let output = REPLY.receive();
            let elapsed = DWT::cycle_count().wrapping_sub(start);
            assert_eq!(output, expected);
            HEPHA_MPU_COST[HEADER + sample*2 + arm].store(elapsed, Relaxed);
        }
    }
    assert!(user::outcome(task).is_none());
    HEPHA_MPU_COST[1].store(0x444f_4e45, Relaxed);
    loop {
        asm::wfi();
    }
}

#[entry]
fn boot() -> ! {
    interrupt::disable();
    HEPHA_MPU_COST[0].store(0x4850_4331, Relaxed);
    let mut cp = cortex_m::Peripherals::take().unwrap();
    let dp = pac::Peripherals::take().unwrap();
    let clocks = dp.RCC.constrain().cfgr.sysclk(84.MHz()).pclk1(42.MHz()).freeze();
    HEPHA_MPU_COST[2].store(clocks.sysclk().to_Hz(), Relaxed);
    cp.DCB.enable_trace();
    cp.DWT.enable_cycle_counter();
    unsafe {
        cp.SCB.set_priority(SystemHandler::PendSV, 0xff);
        cp.SCB.set_priority(SystemHandler::SysTick, 0x80);
    }
    allocator::init_heap();
    cp.SYST.set_clock_source(SystClkSource::Core);
    cp.SYST.set_reload(84_000 - 1);
    cp.SYST.clear_current();
    cp.SYST.enable_interrupt();
    cp.SYST.enable_counter();
    kernel::spawn(supervisor, 2048, 4).unwrap();
    kernel::start();
}

#[exception]
fn SysTick() {
    kernel::tick();
}

#[exception]
unsafe fn HardFault(frame: &ExceptionFrame) -> ! {
    fail(frame.pc())
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    fail(info.location().map_or(0, |loc| loc.line()))
}

fn fail(context: u32) -> ! {
    interrupt::disable();
    HEPHA_MPU_COST[3].store(context, Relaxed);
    HEPHA_MPU_COST[1].store(0x4641_554c, Relaxed);
    loop {
        asm::wfi();
    }
}
