#![no_std]
#![no_main]

extern crate alloc;

use core::cell::{Cell, RefCell};
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU32, Ordering::SeqCst};
use cortex_m::{asm, interrupt::{self, Mutex}, peripheral::{DWT, scb::SystemHandler, syst::SystClkSource}};
use cortex_m_rt::{entry, exception, ExceptionFrame};
use hepha_kernel::{self as kernel, Mailbox, Thread};
use stm32f4xx_hal::{pac, prelude::*, serial::{Serial, config::Config}};

mod allocator;
mod kernel_checks;
mod model;
mod mpu;
mod multimodel;
mod uart_dma;
mod wire;
#[cfg(hepha_wasm)]
use hepha_kernel::wasm::{Runtime, Workspace};
#[cfg(hepha_wasm)]
mod wasm_checks;

const MAGIC: u32 = 0x48455039;
const DONE: u32 = 0x444f4e45;
const HEADER: usize = 8;
const FIELDS: usize = 15;
const SEEDS: u32 = 8;
const MODES: u32 = if cfg!(hepha_wasm) { 4 } else { 2 };
const RECORDS: usize = (SEEDS * MODES) as usize;

#[used]
#[unsafe(no_mangle)]
static HEPHA_PROGRESS_WITNESS: [AtomicU32; HEADER + RECORDS * FIELDS] =
    [const { AtomicU32::new(0) }; HEADER + RECORDS * FIELDS];

#[used]
#[unsafe(no_mangle)]
static HEPHA_MPU_CONTROL: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];

static TX: Mutex<RefCell<Option<uart_dma::TxDma>>> = Mutex::new(RefCell::new(None));

static INFER: Mailbox = Mailbox::new();
static SEND: Mailbox = Mailbox::new();
static SUPERVISOR: Mutex<Cell<Option<Thread>>> = Mutex::new(Cell::new(None));

#[cfg(hepha_wasm)]
static mut GUEST_STORAGE: Workspace = Workspace::new();
#[cfg(hepha_wasm)]
static GUEST_STORAGE_TAKEN: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

static SENDER: Mutex<Cell<Option<Thread>>> = Mutex::new(Cell::new(None));

fn header(index: usize, value: u32) {
    HEPHA_PROGRESS_WITNESS[index].store(value, SeqCst);
}

fn put(round: u32, index: usize, value: u32) {
    HEPHA_PROGRESS_WITNESS[HEADER + round as usize * FIELDS + index].store(value, SeqCst);
}

fn elapsed(round: u32) -> u32 {
    let begin = HEPHA_PROGRESS_WITNESS[HEADER + round as usize * FIELDS + 3].load(SeqCst);
    DWT::cycle_count().wrapping_sub(begin)
}

fn infer_native(stage: u32, seed: u32) -> u32 {
    if stage == 0 { model::classify(seed) } else { model::refine(seed) }
}

fn supervisor_thread() -> Thread {
    interrupt::free(|cs| SUPERVISOR.borrow(cs).get()).expect("supervisor thread registered")
}

extern "C" fn inference() -> ! {
    let supervisor = supervisor_thread();
    let sender = interrupt::free(|cs| SENDER.borrow(cs).get()).expect("sender thread registered");
    #[cfg(hepha_wasm)]
    let mut runtime = {
        assert!(!GUEST_STORAGE_TAKEN.swap(true, SeqCst));
        // This inference thread takes the workspace once and keeps it until reset.
        Runtime::new(unsafe { &mut *(&raw mut GUEST_STORAGE) })
    };
    #[cfg(hepha_wasm)]
    let mut guest = {
        let checks = wasm_checks::run(&mut runtime);
        header(5, checks);
        assert_eq!(checks, wasm_checks::PASSED);
        runtime.load(wasm_checks::MODEL).expect("load the inference guest")
    };
    #[cfg(hepha_wasm)]
    let mut infer = |mode, stage, seed| {
        if mode >= 2 {
            let (name, fuel) = if stage == 0 {
                ("classify", wasm_checks::FIRST_FUEL)
            } else {
                ("refine", wasm_checks::REFINE_FUEL)
            };
            guest.call(name, &[seed], fuel).expect("invoke the inference guest")
        } else {
            infer_native(stage, seed)
        }
    };
    #[cfg(not(hepha_wasm))]
    let infer = |_, stage, seed| infer_native(stage, seed);
    kernel::notify(supervisor).unwrap(); // Initialization precedes timing.
    loop {
        let round = INFER.receive();
        let mode = round / SEEDS;
        let seed = round % SEEDS + 1;
        put(round, 4, elapsed(round));
        let first = infer(mode, 0, seed);
        let follow_up = first & 0x7fff_ffff < 2000;
        put(round, 9, first);
        let checkpoint = elapsed(round);
        put(round, 5, checkpoint);
        let handoff = mode % 2 == 1 && follow_up && meldrt_checkpoint(round, sender, mode, checkpoint);
        if follow_up {
            put(round, 10, infer(mode, 1, seed));
        }
        put(round, 2, u32::from(handoff));
        put(round, 6, elapsed(round));
        kernel::notify(supervisor).unwrap();
    }
}

fn deadlines(mode: u32) -> (u32, u32) {
    if mode < 2 { (1000, 6000) } else { (10000, 1500000) }
}

fn meldrt_checkpoint(round: u32, sender: Thread, mode: u32, sampled: u32) -> bool {
    use kernel::meldrt::{Job, ReadyPair};

    let now_us = sampled / 84;
    let first_us = (sampled - HEPHA_PROGRESS_WITNESS[
        HEADER + round as usize * FIELDS + 4
    ].load(SeqCst)).div_ceil(84);
    // The continuation runs the same classifier 64 times. The sender blocks
    // after submitting DMA, so charge setup to CPU and transmission to the wire.
    let remaining_us = first_us * 64;
    let (peer_due, report_due) = deadlines(mode);
    let state = ReadyPair {
        report: Job { cpu_us: remaining_us, serial_us: 0, deadline_us: report_due },
        peer: Job { cpu_us: 30, serial_us: wire::service_us(8), deadline_us: peer_due },
        now_us,
        serial_ready_us: now_us,
        frame_us: 0,
        prefer_peer_on_tie: 0,
        observed_cpu_us: 0,
        report_invocations: 1,
        peer_invocations: 1,
        background_us: 0,
        reserve_margin_us: 0,
    };
    put(round, 11, remaining_us);
    put(round, 12, peer_due);
    put(round, 13, report_due);
    kernel::inference_checkpoint(sender, state, 0)
}

extern "C" fn sender() -> ! {
    let supervisor = supervisor_thread();
    let mut uart = interrupt::free(|cs| TX.borrow(cs).borrow_mut().take()).expect("configured UART");
    wire::verify_arbitration(&mut uart);
    header(7, 0x3ff);
    kernel::notify(supervisor).unwrap();
    loop {
        let round = SEND.receive();
        if round == multimodel::START_WIRE {
            multimodel::send_round(&mut uart);
            kernel::notify(supervisor).unwrap();
            continue;
        }
        let bytes = [0xa5, 0x5a, round as u8, (round as u8) ^ 0xff, 1, 2, 3, 4];
        let (due_us, _) = deadlines(round / SEEDS);
        let mut pending = [Some(wire::Record { bytes: &bytes, due_us, ticket: round })];
        let release = HEPHA_PROGRESS_WITNESS[HEADER + round as usize * FIELDS + 3].load(SeqCst);
        let (_, transfer) = wire::transmit_next(&mut uart, &mut pending, release, 0)
            .expect("round UART record");
        put(round, 7, transfer.start.wrapping_sub(release));
        put(round, 8, transfer.wire_done.wrapping_sub(release));
        put(round, 14, transfer.dma_done.wrapping_sub(release));
        kernel::notify(supervisor).unwrap();
    }
}

extern "C" fn supervisor() -> ! {
    kernel_checks::run();
    interrupt::free(|cs| SUPERVISOR.borrow(cs).set(kernel::current_thread()));
    let sender = kernel::spawn(sender, 2048, 13).expect("UART thread slot");
    interrupt::free(|cs| SENDER.borrow(cs).set(Some(sender)));
    kernel::spawn(inference, 8192, 12).expect("inference thread slot");
    kernel::take_notification();
    kernel::take_notification();
    for round in 0..RECORDS as u32 {
        put(round, 0, round / SEEDS);
        put(round, 1, round % SEEDS + 1);
        interrupt::free(|_| {
            put(round, 3, DWT::cycle_count());
            assert!(INFER.send(round));
            assert!(SEND.send(round));
        });
        kernel::take_notification();
        kernel::take_notification();
        header(4, round + 1);
    }
    multimodel::run(&SEND);
    header(7, 0x7ff);
    header(1, DONE);
    loop {
        asm::wfi();
    }
}

#[exception]
fn SysTick() {
    kernel::tick();
    multimodel::tick();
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
    for (word, value) in HEPHA_MPU_CONTROL.iter().zip(mpu::verify(&mut cp.MPU)) {
        word.store(value, SeqCst);
    }
    // PendSV must run after every other interrupt exits.
    unsafe {
        cp.SCB.set_priority(SystemHandler::PendSV, 0xff);
        cp.SCB.set_priority(SystemHandler::SysTick, 0x80);
    }
    let pins = dp.GPIOA.split();
    let cfg = Config::default().baudrate(wire::BAUD.bps());
    let uart = Serial::tx(dp.USART2, pins.pa2, cfg, &clocks).unwrap();
    interrupt::free(|cs| TX.borrow(cs).borrow_mut().replace(uart_dma::TxDma::new(uart, dp.DMA1)));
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
