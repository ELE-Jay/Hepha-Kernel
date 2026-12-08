#![no_std]
#![no_main]
#![feature(asm_experimental_arch)]

extern crate self as hepha_kernel;

#[path = "../../src/kernel/meldrt.rs"]
pub mod meldrt;
#[path = "../../model.rs"]
mod model;
mod port;
#[path = "../../src/wasm/mod.rs"]
pub mod wasm;
#[path = "../../wasm_checks.rs"]
mod wasm_checks;

use core::{cell::UnsafeCell, panic::PanicInfo, sync::atomic::{AtomicU32, Ordering::Relaxed}};
use esp_hal::{clock::CpuClock, uart::{Config, Uart}};
use meldrt::{Job, ReadyPair, meldrt_joint_released_checkpoint_pair};
use port::{Thread, cycles};
use wasm::{Runtime, Workspace};

const SEEDS: u32 = 8;
const ROUNDS: usize = 4 * SEEDS as usize;
const UART_WIRE_US: u32 = 695; // Eight 8N1 bytes at 115200 baud.
static ROUND: AtomicU32 = AtomicU32::new(0);
static BEGIN: AtomicU32 = AtomicU32::new(0);
static WORDS: [AtomicU32; 10] = [const { AtomicU32::new(0) }; 10];
static ROWS: [AtomicU32; ROUNDS * 10] = [const { AtomicU32::new(0) }; ROUNDS * 10];
static ISOLATION: AtomicU32 = AtomicU32::new(0);
static SUPERVISOR: port::ProCpu<Option<Thread>> = port::ProCpu(UnsafeCell::new(None));
static INFER: port::ProCpu<Option<Thread>> = port::ProCpu(UnsafeCell::new(None));
static SENDER: port::ProCpu<Option<Thread>> = port::ProCpu(UnsafeCell::new(None));
static mut STORAGE: Workspace = Workspace::new();

unsafe extern "C" {
    fn ets_printf(format: *const core::ffi::c_char, ...) -> core::ffi::c_int;
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    let location = info.location().map_or(0, |loc| loc.line());
    unsafe { ets_printf(c"HEPHA ESP32 FAIL line=%u\n".as_ptr(), location) };
    port::idle()
}

fn put(index: usize, value: u32) {
    WORDS[index].store(value, Relaxed);
}

fn get(index: usize) -> u32 {
    WORDS[index].load(Relaxed)
}

fn elapsed() -> u32 {
    cycles().wrapping_sub(BEGIN.load(Relaxed))
}

fn deadlines(mode: u32) -> (u32, u32) {
    if mode < 2 { (1000, 6000) } else { (10000, 1500000) }
}

extern "C" fn inference() -> ! {
    let supervisor = SUPERVISOR.read().unwrap();
    let sender = SENDER.read().unwrap();
    // This is the only thread using the interpreter workspace.
    let mut runtime = Runtime::new(unsafe { &mut *(&raw mut STORAGE) });
    let checks = wasm_checks::run(&mut runtime);
    assert_eq!(checks, wasm_checks::PASSED);
    let mut guest = runtime.load(wasm_checks::MODEL).unwrap();
    ISOLATION.store(checks, Relaxed);
    port::notify(supervisor);
    loop {
        port::take_notification();
        let round = ROUND.load(Relaxed);
        let mode = round / SEEDS;
        let seed = round % SEEDS + 1;
        let mut evaluate = |follow_up| {
            if mode >= 2 {
                let (func, fuel) = if follow_up {
                    ("refine", wasm_checks::REFINE_FUEL)
                } else {
                    ("classify", wasm_checks::FIRST_FUEL)
                };
                guest.call(func, &[seed], fuel).unwrap()
            } else if follow_up {
                model::refine(seed)
            } else {
                model::classify(seed)
            }
        };
        let start = elapsed();
        let first = evaluate(false);
        let checkpoint = elapsed();
        let follow_up = first & 0x7fff_ffff < 2000;
        let mut remaining = 0;
        let mut accepted = false;
        if mode % 2 == 1 && follow_up {
            remaining = (checkpoint - start).div_ceil(port::CYCLES_PER_US) * 64;
            let now = checkpoint / port::CYCLES_PER_US;
            let (peer_deadline, report_deadline) = deadlines(mode);
            let state = ReadyPair {
                report: Job { cpu_us: remaining, serial_us: 0, deadline_us: report_deadline },
                peer: Job { cpu_us: 30, serial_us: UART_WIRE_US, deadline_us: peer_deadline },
                now_us: now, serial_ready_us: now, frame_us: 0,
                prefer_peer_on_tie: 0, observed_cpu_us: 0, report_invocations: 1, peer_invocations: 1,
                background_us: 0, reserve_margin_us: 0,
            };
            if meldrt_joint_released_checkpoint_pair(state, 0) == 1 {
                accepted = port::handoff(sender);
            }
        }
        let tail = if follow_up { evaluate(true) } else { 0 };
        put(0, start);
        put(1, checkpoint);
        put(2, elapsed());
        put(3, first);
        put(4, tail);
        put(5, remaining);
        put(6, u32::from(accepted));
        port::notify(supervisor);
    }
}

extern "C" fn sender() -> ! {
    let supervisor = SUPERVISOR.read().unwrap();
    loop {
        port::take_notification();
        let round = ROUND.load(Relaxed);
        let mode = (round / SEEDS) as u8;
        let seed = (round % SEEDS + 1) as u8;
        let check = b"0123456789abcdef"[(mode ^ seed) as usize];
        let [start, finish] = port::transmit(&[b'F', b'R', b'M', b'0' + mode, b'0' + seed, check, b'\r', b'\n']);
        let begin = BEGIN.load(Relaxed);
        put(7, start.wrapping_sub(begin));
        put(8, finish.wrapping_sub(begin));
        put(9, port::uart_interrupts());
        port::notify(supervisor);
    }
}

extern "C" fn supervisor() -> ! {
    port::take_notification(); // Wasm startup and isolation precede timing.
    let inference = INFER.read().unwrap();
    let sender = SENDER.read().unwrap();
    port::drain_console();
    for round in 0..ROUNDS {
        ROUND.store(round as u32, Relaxed);
        BEGIN.store(cycles(), Relaxed);
        port::notify(inference);
        port::notify(sender);
        port::take_notification();
        port::take_notification();
        for field in 0..10 {
            ROWS[round * 10 + field].store(get(field), Relaxed);
        }
    }
    port::drain_console();
    unsafe {
        ets_printf(c"HEPHA ESP32 BEGIN %u 1 1000\n".as_ptr(), port::CPU_HZ);
        ets_printf(c"HEPHA ESP32 ISOLATION %u\n".as_ptr(), ISOLATION.load(Relaxed));
    }
    for round in 0..ROUNDS {
        let word = |field: usize| ROWS[round * 10 + field].load(Relaxed);
        unsafe {
            ets_printf(c"HEPHA ESP32 JOB %u %u %u %u %u %u %u %u %u %u %u\n".as_ptr(),
                       round, word(0), word(1), word(2), word(3), word(4),
                       word(5), word(6), word(7), word(8), word(9));
        }
    }
    unsafe { ets_printf(c"HEPHA ESP32 DONE 32\n".as_ptr()) };
    port::idle()
}

#[esp_hal::main]
fn main() -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    let uart = Uart::new(peripherals.UART0, Config::default()).unwrap().with_tx(peripherals.GPIO1);
    // Only boot code writes these handles, before dispatch is enabled on PRO CPU.
    unsafe {
        *SUPERVISOR.0.get() = Some(port::spawn(supervisor, 4096, 4));
        *INFER.0.get() = Some(port::spawn(inference, 8192, 12));
        *SENDER.0.get() = Some(port::spawn(sender, 3072, 13));
    }
    port::start(uart)
}
