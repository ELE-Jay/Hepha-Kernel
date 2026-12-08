#![no_std]
#![no_main]
#![feature(asm_experimental_arch)]

#[path = "../../src/acoustic.rs"]
mod acoustic;
#[path = "../../src/mnist.rs"]
mod mnist;
mod port;

use acoustic::{Layer, Network};
use core::{cell::UnsafeCell, panic::PanicInfo, sync::atomic::{AtomicU32, Ordering::Relaxed}};
use esp_hal::{clock::CpuClock, uart::{Config, Uart}};
use port::{Thread, cycles};

const ASC_NETWORK: Network = include!(concat!(env!("OUT_DIR"), "/asc-network.rs"));
const ASC_INPUTS: &[u8; acoustic::INPUT_BYTES * acoustic::INPUTS] =
    include_bytes!(concat!(env!("OUT_DIR"), "/asc-inputs.bin"));
const MNIST_WEIGHTS: &[u8; mnist::WEIGHTS_BYTES] =
    include_bytes!(concat!(env!("OUT_DIR"), "/mnist-weights.bin"));
const MNIST_IMAGES: &[u8; mnist::IMAGES_BYTES] =
    include_bytes!(concat!(env!("OUT_DIR"), "/mnist-images.bin"));
const CASES: usize = mnist::INPUTS as usize + acoustic::INPUTS;
const WORDS: usize = 8;

static mut VISUAL_WORK: mnist::Workspace = mnist::Workspace::new();
static mut ACOUSTIC_WORK: acoustic::Workspace = acoustic::Workspace::new();
static ROWS: [AtomicU32; CASES * WORDS] = [const { AtomicU32::new(0) }; CASES * WORDS];
static PENDING: AtomicU32 = AtomicU32::new(0);
static INPUT: AtomicU32 = AtomicU32::new(0);
static ORIGIN: AtomicU32 = AtomicU32::new(0);
static SUPERVISOR: port::ProCpu<Option<Thread>> = port::ProCpu(UnsafeCell::new(None));
static VISUAL: port::ProCpu<Option<Thread>> = port::ProCpu(UnsafeCell::new(None));
static SOUND: port::ProCpu<Option<Thread>> = port::ProCpu(UnsafeCell::new(None));
static SENDER: port::ProCpu<Option<Thread>> = port::ProCpu(UnsafeCell::new(None));

unsafe extern "C" {
    fn ets_printf(format: *const core::ffi::c_char, ...) -> core::ffi::c_int;
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    let line = info.location().map_or(0, |loc| loc.line());
    unsafe { ets_printf(c"HEPHA ESP32 FAIL line=%u\n".as_ptr(), line) };
    port::idle()
}

fn elapsed() -> u32 {
    cycles().wrapping_sub(ORIGIN.load(Relaxed))
}

fn record(slot: usize) -> &'static [AtomicU32] {
    &ROWS[slot * WORDS..][..WORDS]
}

fn publish(kind: usize, index: usize, result: [u32; 3], start: u32) {
    let finished = elapsed();
    let slot = if kind == 0 { index } else { mnist::INPUTS as usize + index };
    for (word, value) in record(slot).iter().zip([result[0], result[1], result[2], start, finished]) {
        word.store(value, Relaxed);
    }
    assert_eq!(PENDING.fetch_or(1 << kind, Relaxed) & (1 << kind), 0);
    port::notify(SENDER.read().unwrap());
}

extern "C" fn visual() -> ! {
    // This thread exclusively owns the graph workspace.
    let work = unsafe { &mut *(&raw mut VISUAL_WORK) };
    loop {
        port::take_notification();
        let index = INPUT.load(Relaxed);
        let start = elapsed();
        let result = work.predict(MNIST_WEIGHTS, MNIST_IMAGES, index).unwrap();
        publish(0, index as usize, [result.label, result.digest, result.margin], start);
    }
}

extern "C" fn sound() -> ! {
    let work = unsafe { &mut *(&raw mut ACOUSTIC_WORK) };
    loop {
        port::take_notification();
        let index = INPUT.load(Relaxed) as usize;
        let start = elapsed();
        let input = &ASC_INPUTS[index * acoustic::INPUT_BYTES..][..acoustic::INPUT_BYTES];
        let scores = work.predict(&ASC_NETWORK, input.try_into().unwrap());
        let maximum = *scores.iter().max().unwrap();
        let label = scores.iter().position(|&score| score == maximum).unwrap();
        let mut sorted = scores;
        sorted.sort_unstable();
        let margin = (i32::from(maximum) - i32::from(sorted[1])) as u32;
        let digest = scores.into_iter().fold(2_166_136_261u32, |acc, score| {
            (acc ^ u32::from(score as u8)).wrapping_mul(16_777_619)
        });
        publish(1, index, [label as u32, digest, margin], start);
    }
}

extern "C" fn sender() -> ! {
    let supervisor = SUPERVISOR.read().unwrap();
    loop {
        port::take_notification();
        let index = INPUT.load(Relaxed) as usize;
        let kind = PENDING.load(Relaxed).trailing_zeros() as usize;
        assert!(kind < 2);
        PENDING.fetch_and(!(1 << kind), Relaxed);
        let slot = if kind == 0 { index } else { mnist::INPUTS as usize + index };
        let row = record(slot);
        let frame = [b'T', b'M', b'0' + kind as u8, b'0' + (index / 10) as u8,
                     b'0' + (index % 10) as u8, b'!', b'\r', b'\n'];
        let [start, end] = port::transmit(&frame);
        let origin = ORIGIN.load(Relaxed);
        row[5].store(start.wrapping_sub(origin), Relaxed);
        row[6].store(end.wrapping_sub(origin), Relaxed);
        row[7].store(port::uart_interrupts(), Relaxed);
        port::notify(supervisor);
    }
}

extern "C" fn supervisor() -> ! {
    port::drain_console();
    ORIGIN.store(cycles(), Relaxed);
    for index in 0..mnist::INPUTS {
        INPUT.store(index, Relaxed);
        port::notify(VISUAL.read().unwrap());
        let paired = index < acoustic::INPUTS as u32;
        if paired {
            port::notify(SOUND.read().unwrap());
        }
        port::take_notification();
        if paired {
            port::take_notification();
        }
    }
    port::drain_console();
    unsafe { ets_printf(c"HEPHA ESP32 TINYML 240000000 1 1000\n".as_ptr()) };
    for slot in 0..CASES {
        let row = record(slot);
        let word = |index: usize| row[index].load(Relaxed);
        unsafe {
            ets_printf(c"HEPHA ESP32 CASE %u %u %u %u %u %u %u %u %u\n".as_ptr(),
                       slot as u32, word(0), word(1), word(2), word(3), word(4),
                       word(5), word(6), word(7));
        }
    }
    unsafe { ets_printf(c"HEPHA ESP32 DONE 44\n".as_ptr()) };
    port::idle()
}

#[esp_hal::main]
fn main() -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    let uart = Uart::new(peripherals.UART0, Config::default()).unwrap().with_tx(peripherals.GPIO1);
    // Threads are created before the first interrupt can dispatch them.
    unsafe {
        *SUPERVISOR.0.get() = Some(port::spawn(supervisor, 3072, 4));
        *SENDER.0.get() = Some(port::spawn(sender, 3072, 10));
        *VISUAL.0.get() = Some(port::spawn(visual, 4096, 12));
        *SOUND.0.get() = Some(port::spawn(sound, 4096, 12));
    }
    port::start(uart)
}
