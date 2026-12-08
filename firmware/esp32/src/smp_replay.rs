//! Replay the same model pair and USART report on one or two affinity queues.

#![no_std]
#![no_main]
#![feature(asm_experimental_arch)]

#[path = "../../src/acoustic.rs"]
mod acoustic;
#[path = "../../src/mnist.rs"]
mod mnist;
mod smp_port;

use acoustic::{Layer, Network};
use core::{cell::RefCell, panic::PanicInfo, sync::atomic::{AtomicBool, AtomicU32, Ordering}};
use critical_section::Mutex;
use esp_hal::{Blocking, clock::CpuClock, cpu_control::{CpuControl, Stack},
              interrupt::software::SoftwareInterruptControl, uart::{Config, Uart},
              xtensa_lx::timer};
use smp_port as port;

const NETWORK: Network = include!(concat!(env!("OUT_DIR"), "/asc-network.rs"));
const AUDIO: &[u8; acoustic::INPUT_BYTES * acoustic::INPUTS] =
    include_bytes!(concat!(env!("OUT_DIR"), "/asc-inputs.bin"));
const WEIGHTS: &[u8; mnist::WEIGHTS_BYTES] = include_bytes!(concat!(env!("OUT_DIR"), "/mnist-weights.bin"));
const IMAGES: &[u8; mnist::IMAGES_BYTES] = include_bytes!(concat!(env!("OUT_DIR"), "/mnist-images.bin"));
const TRIALS: u32 = 8;
const FIELDS: usize = 14;

static mut APP_STACK: Stack<8192> = Stack::new();
static mut VISUAL: mnist::Workspace = mnist::Workspace::new();
static mut SOUND: acoustic::Workspace = acoustic::Workspace::new();
static SOUND_BUSY: AtomicBool = AtomicBool::new(false);
static ROUND: AtomicU32 = AtomicU32::new(0);
static ROWS: [AtomicU32; TRIALS as usize * FIELDS] = [const { AtomicU32::new(0) }; TRIALS as usize * FIELDS];
static TASKS: Mutex<RefCell<Option<[port::Task; 5]>>> = Mutex::new(RefCell::new(None));
static UART: Mutex<RefCell<Option<Uart<'static, Blocking>>>> = Mutex::new(RefCell::new(None));

unsafe extern "C" {
    fn ets_printf(format: *const core::ffi::c_char, ...) -> core::ffi::c_int;
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    let line = info.location().map_or(0, |loc| loc.line());
    unsafe {
        ets_printf(c"HEPHA ESP32 FAIL SMP core=%u line=%u boot=%u\n".as_ptr(),
                   port::cpu() as u32, line, port::app_boot_step())
    };
    port::idle()
}

fn task(index: usize) -> port::Task {
    critical_section::with(|cs| TASKS.borrow(cs).borrow().unwrap()[index])
}

fn values(trial: u32) -> &'static [AtomicU32] {
    &ROWS[trial as usize * FIELDS..][..FIELDS]
}

fn publish(trial: u32, worker: usize, begin: u32, result: [u32; 3]) {
    let done = port::time();
    let row = values(trial);
    let offset = 2 + worker * 5;
    for (word, value) in row[offset..].iter().zip([begin, done, result[0], result[1], result[2]]) {
        word.store(value, Ordering::Relaxed);
    }
    port::notify(task(0));
}

extern "C" fn visual() -> ! {
    // The only visual worker owns this workspace for the entire run.
    let model = unsafe { &mut *(&raw mut VISUAL) };
    loop {
        port::take_notification();
        let trial = ROUND.load(Ordering::Acquire);
        let begin = port::time();
        let result = model.predict(WEIGHTS, IMAGES, trial / 2).unwrap();
        publish(trial, 0, begin, [result.label, result.digest, result.margin]);
    }
}

extern "C" fn sound() -> ! {
    loop {
        port::take_notification();
        let trial = ROUND.load(Ordering::Acquire);
        let begin = port::time();
        let offset = (trial / 2) as usize * acoustic::INPUT_BYTES;
        let input = &AUDIO[offset..][..acoustic::INPUT_BYTES];
        assert!(!SOUND_BUSY.swap(true, Ordering::Acquire));
        // Only the currently assigned audio worker holds SOUND_BUSY.
        let scores = unsafe { &mut *(&raw mut SOUND) }.predict(&NETWORK, input.try_into().unwrap());
        SOUND_BUSY.store(false, Ordering::Release);
        let maximum = *scores.iter().max().unwrap();
        let label = scores.iter().position(|&score| score == maximum).unwrap();
        let mut sorted = scores;
        sorted.sort_unstable();
        let margin = (i32::from(maximum) - i32::from(sorted[1])) as u32;
        let digest = scores.into_iter().fold(2_166_136_261u32, |acc, score| {
            (acc ^ u32::from(score as u8)).wrapping_mul(16_777_619)
        });
        assert_eq!(port::cpu() as u32, values(trial)[1].load(Ordering::Relaxed));
        publish(trial, 1, begin, [label as u32, digest, margin]);
    }
}

extern "C" fn sender() -> ! {
    let mut uart = critical_section::with(|cs| UART.borrow(cs).borrow_mut().take().unwrap());
    loop {
        port::take_notification();
        let trial = ROUND.load(Ordering::Acquire);
        let frame = [b'S', b'M', b'0' + trial as u8, b'T', b'X', b'!', b'\r', b'\n'];
        let begin = port::time();
        let started = timer::get_cycle_count();
        assert_eq!(uart.write_bytes(&frame).unwrap(), frame.len());
        while uart.flush().is_err() {
            assert!(timer::get_cycle_count().wrapping_sub(started) < 4_800_000, "UART did not drain");
        }
        let end = port::time();
        values(trial)[12].store(begin, Ordering::Relaxed);
        values(trial)[13].store(end, Ordering::Relaxed);
        port::notify(task(0));
    }
}

extern "C" fn supervise() -> ! {
    for trial in 0..TRIALS {
        let dual = (trial ^ (trial / 2)) & 1;
        let row = values(trial);
        row[0].store(port::time(), Ordering::Relaxed);
        row[1].store(dual, Ordering::Relaxed);
        ROUND.store(trial, Ordering::Release);
        port::notify(task(1));
        port::notify(task(2));
        port::notify(task(3 + dual as usize));
        for _ in 0..3 {
            port::take_notification();
        }
    }
    let [pro, app] = port::ipis();
    let (events, lost) = port::trace_len();
    unsafe { ets_printf(c"HEPHA ESP32 SMP 240000000 1000 %u %u %u %u\n".as_ptr(), pro, app,
                        events as u32, lost as u32) };
    for trial in 0..TRIALS {
        let r = values(trial);
        let get = |i: usize| r[i].load(Ordering::Relaxed);
        unsafe {
            ets_printf(c"HEPHA ESP32 PAIR %u %u %u %u %u %u %u %u %u %u %u %u %u %u %u\n".as_ptr(),
                       trial, get(0), get(1), get(2), get(3), get(4), get(5), get(6), get(7),
                       get(8), get(9), get(10), get(11), get(12), get(13));
        }
    }
    for i in 0..events {
        let [time, core, kind, thread] = port::trace_event(i);
        unsafe { ets_printf(c"HEPHA ESP32 SWITCH %u %u %u %u\n".as_ptr(), time, core, kind, thread) };
    }
    unsafe { ets_printf(c"HEPHA ESP32 DONE 8\n".as_ptr()) };
    port::idle()
}

#[esp_hal::main]
fn main() -> ! {
    let peripherals = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    let uart = Uart::new(peripherals.UART0, Config::default()).unwrap().with_tx(peripherals.GPIO1);
    let interrupts = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    let roles = [port::spawn(0, supervise, 4096, 3), port::spawn(0, sender, 2048, 9),
                 port::spawn(0, visual, 4096, 11), port::spawn(0, sound, 4096, 12),
                 port::spawn(1, sound, 4096, 12)];
    critical_section::with(|cs| {
        TASKS.borrow(cs).replace(Some(roles));
        UART.borrow(cs).replace(Some(uart));
    });
    let app_irq = interrupts.software_interrupt1;
    let mut cores = CpuControl::new(peripherals.CPU_CTRL);
    // APP uses this dedicated bootstrap stack until its native scheduler
    // selects the first permanent task stack. The guard stays live.
    let _guard = cores.start_app_core(unsafe { &mut *(&raw mut APP_STACK) },
                                     move || port::start_app(app_irq)).unwrap();
    let delay = esp_hal::delay::Delay::new();
    for _ in 0..1000 {
        if port::app_boot_step() == 3 {
            port::start_pro(interrupts.software_interrupt0);
        }
        // Only the bootstrap waits. Keep the shared kernel lock available to APP.
        delay.delay_micros(500);
    }
    panic!("APP CPU did not come online")
}
