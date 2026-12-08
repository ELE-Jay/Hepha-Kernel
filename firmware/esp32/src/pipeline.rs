//! Scale the same TinyML fixtures to three native workers and a control/UART pipeline.

#![no_std]
#![no_main]
#![feature(asm_experimental_arch)]

#[cfg(not(feature = "phase2-sweep"))]
#[path = "../../src/acoustic.rs"]
mod acoustic;
#[allow(dead_code)]
#[path = "../../src/mnist.rs"]
mod mnist;
mod smp_port;
#[cfg(feature = "phase2-sweep")]
mod phase2_sweep;
#[cfg(feature = "phase2-migrate")]
mod phase2_migrate;

#[cfg(not(feature = "phase2-sweep"))]
use acoustic::{Layer, Network};
use core::{cell::RefCell, panic::PanicInfo, sync::atomic::{AtomicU32, Ordering::*}};
use critical_section::Mutex;
use esp_hal::{Blocking, clock::CpuClock, cpu_control::{CpuControl, Stack},
              interrupt::software::SoftwareInterruptControl, uart::{Config, Uart, UartTx},
              xtensa_lx::timer};
#[cfg(feature = "pipeline-rx")]
use esp_hal::{interrupt::InterruptConfigurable, uart::{UartInterrupt, UartRx}};
use smp_port as port;

#[cfg(not(feature = "phase2-sweep"))]
const NETWORK: Network = include!(concat!(env!("OUT_DIR"), "/asc-network.rs"));
#[cfg(not(feature = "phase2-sweep"))]
const AUDIO: &[u8; acoustic::INPUT_BYTES * acoustic::INPUTS] =
    include_bytes!(concat!(env!("OUT_DIR"), "/asc-inputs.bin"));
const WEIGHTS: &[u8; mnist::WEIGHTS_BYTES] = include_bytes!(concat!(env!("OUT_DIR"), "/mnist-weights.bin"));
#[cfg(not(feature = "phase2-sweep"))]
const IMAGES: &[u8; mnist::IMAGES_BYTES] = include_bytes!(concat!(env!("OUT_DIR"), "/mnist-images.bin"));
const TRIALS: u32 = if cfg!(feature = "phase2-migrate") && !cfg!(feature = "phase3-batch") { 6 }
                    else if cfg!(feature = "phase2-sweep") { 7 } else { 8 };
const WORDS: usize = 11;

static mut APP_STACK: Stack<8192> = Stack::new();
static mut CAMERA_A: mnist::Workspace = mnist::Workspace::new();
static mut CAMERA_B: mnist::Workspace = mnist::Workspace::new();
#[cfg(not(feature = "phase2-sweep"))]
static mut MICROPHONE: acoustic::Workspace = acoustic::Workspace::new();
#[cfg(feature = "phase2-sweep")]
static mut MICROPHONE: phase2_sweep::SpeechWorkspace = phase2_sweep::SpeechWorkspace::new();
static READY: AtomicU32 = AtomicU32::new(0);
static QUEUED: AtomicU32 = AtomicU32::new(0);
static TRIAL: AtomicU32 = AtomicU32::new(0);
#[cfg(feature = "phase3-batch")]
static EPISODE: AtomicU32 = AtomicU32::new(0);
static SEQUENCE: AtomicU32 = AtomicU32::new(0);
static RELEASES: [AtomicU32; TRIALS as usize] = [const { AtomicU32::new(0) }; TRIALS as usize];
static RESULTS: [AtomicU32; TRIALS as usize * 3 * WORDS] =
    [const { AtomicU32::new(0) }; TRIALS as usize * 3 * WORDS];
static TASKS: Mutex<RefCell<Option<[port::Task; 6]>>> = Mutex::new(RefCell::new(None));
#[cfg(feature = "phase2-migrate")]
static APP_TASKS: Mutex<RefCell<Option<[port::Task; 2]>>> = Mutex::new(RefCell::new(None));
static UART: Mutex<RefCell<Option<UartTx<'static, Blocking>>>> = Mutex::new(RefCell::new(None));
#[cfg(feature = "pipeline-rx")]
static RECEIVER: Mutex<RefCell<Option<UartRx<'static, Blocking>>>> = Mutex::new(RefCell::new(None));
#[cfg(feature = "pipeline-rx")]
static RX_AT: [AtomicU32; TRIALS as usize] = [const { AtomicU32::new(0) }; TRIALS as usize];

unsafe extern "C" {
    fn ets_printf(format: *const core::ffi::c_char, ...) -> core::ffi::c_int;
}

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    unsafe {
        ets_printf(c"HEPHA ESP32 FAIL PIPELINE line=%u core=%u\n".as_ptr(),
                   info.location().map_or(0, |loc| loc.line()), port::cpu() as u32)
    };
    port::idle()
}

fn task(which: usize) -> port::Task {
    #[cfg(feature = "phase2-migrate")]
    if which >= 6 {
        return critical_section::with(|cs| APP_TASKS.borrow(cs).borrow().unwrap()[which-6]);
    }
    critical_section::with(|cs| TASKS.borrow(cs).borrow().unwrap()[which])
}

fn row(trial: u32, model: usize) -> &'static [AtomicU32] {
    &RESULTS[(trial as usize * 3 + model) * WORDS..][..WORDS]
}

fn publish(trial: u32, model: usize, start: u32, output: [u32; 3]) {
    let stamp = port::time();
    #[cfg(feature = "phase3-lookahead")]
    if model == 0 {
        port::retire_release(task(3));
    }
    #[cfg(feature = "phase3-placement-holdout")]
    if model == 1 && phase2_migrate::staggered(trial) {
        port::retire_release(task(4));
    }
    let record = row(trial, model);
    for (word, value) in record.iter().zip(
        [start, stamp, output[0], output[1], output[2], port::cpu() as u32])
    {
        word.store(value, Relaxed);
    }
    let mask = 1 << model;
    assert_eq!(READY.fetch_or(mask, Release) & mask, 0);
    port::notify(task(1));
}

fn vision(workspace: &mut mnist::Workspace, model: usize) -> ! {
    loop {
        port::take_notification();
        let trial = TRIAL.load(Acquire);
        let start = port::time();
        #[cfg(feature = "phase3-placement-holdout")]
        phase2_migrate::record_a_release(trial);
        #[cfg(not(feature = "phase2-sweep"))]
        let out = workspace.predict(WEIGHTS, IMAGES, trial / 2 + u32::from(model == 2)).unwrap();
        #[cfg(feature = "phase2-sweep")]
        let out = phase2_sweep::vision(workspace, sample(trial), workload(trial), model,
                                       RELEASES[trial as usize].load(Acquire));
        publish(trial, model, start, [out.label, out.digest, out.margin]);
    }
}

extern "C" fn first_camera() -> ! {
    // Each camera task exclusively owns its activation arena.
    vision(unsafe { &mut *(&raw mut CAMERA_A) }, 0)
}

extern "C" fn second_camera() -> ! {
    #[cfg(feature = "phase2-migrate")]
    phase2_migrate::camera();
    #[cfg(not(feature = "phase2-migrate"))]
    vision(unsafe { &mut *(&raw mut CAMERA_B) }, 2)
}

#[cfg(feature = "phase2-sweep")]
fn sample(trial: u32) -> u32 {
    #[cfg(feature = "phase3-batch")]
    return (trial + EPISODE.load(Acquire)*7) % 23;
    #[cfg(all(not(feature = "phase3-batch"), feature = "phase3-placement-holdout"))]
    return [8, 13][workload(trial) as usize];
    #[cfg(not(any(feature = "phase3-batch", feature = "phase3-placement-holdout")))]
    return workload(trial);
}

#[cfg(feature = "phase2-sweep")]
fn workload(trial: u32) -> u32 {
    if cfg!(feature = "phase2-migrate") && !cfg!(feature = "phase3-batch") { trial / 3 }
    else { trial }
}

#[cfg(not(feature = "phase2-sweep"))]
extern "C" fn audio() -> ! {
    // This task is the sole owner of the ASC workspace on APP.
    let workspace = unsafe { &mut *(&raw mut MICROPHONE) };
    loop {
        port::take_notification();
        let trial = TRIAL.load(Acquire);
        let start = port::time();
        let offset = (trial / 2) as usize * acoustic::INPUT_BYTES;
        let scores = workspace.predict(&NETWORK, AUDIO[offset..][..acoustic::INPUT_BYTES].try_into().unwrap());
        let maximum = *scores.iter().max().unwrap();
        let label = scores.iter().position(|&score| score == maximum).unwrap();
        let mut sorted = scores;
        sorted.sort_unstable();
        let margin = (i32::from(maximum) - i32::from(sorted[1])) as u32;
        let hash = scores.into_iter().fold(2_166_136_261u32, |h, score| {
            (h ^ u32::from(score as u8)).wrapping_mul(16_777_619)
        });
        publish(trial, 1, start, [label as u32, hash, margin]);
    }
}

#[cfg(feature = "phase2-sweep")]
extern "C" fn audio() -> ! {
    // This audio task owns the only speech activation workspace.
    let workspace = unsafe { &mut *(&raw mut MICROPHONE) };
    loop {
        port::take_notification();
        let trial = TRIAL.load(Acquire);
        let start = port::time();
        let mode = if cfg!(feature = "phase3-placement-holdout") && workload(trial) == 1 { 6 }
                   else { workload(trial) };
        let release = RELEASES[trial as usize].load(Acquire);
        #[cfg(feature = "phase3-late-target")]
        phase2_migrate::speech_burst(trial, workspace, release);
        let result = phase2_sweep::speech(workspace, sample(trial), mode, release);
        publish(trial, 1, start, result);
    }
}

fn take(mask: &AtomicU32) -> usize {
    let next = mask.load(Acquire).trailing_zeros() as usize;
    assert!(next < 3);
    mask.fetch_and(!(1 << next), AcqRel);
    next
}

#[cfg(feature = "pipeline-rx")]
fn rx_irq_enabled(enable: bool) {
    // The console port is initialized exclusively by this firmware; this bit
    // controls only the receive FIFO interrupt used by the split RX driver.
    let regs = unsafe { &*esp_hal::peripherals::UART0::PTR };
    regs.int_clr().write(|w| w.rxfifo_full().clear_bit_by_one());
    regs.int_ena().modify(|_, w| w.rxfifo_full().bit(enable));
}

#[cfg(feature = "pipeline-rx")]
#[esp_hal::handler]
fn receive_irq() {
    rx_irq_enabled(false);
    let trial = TRIAL.load(Acquire) as usize;
    RX_AT[trial].store(port::time(), Release);
    port::notify(task(1));
}

extern "C" fn control() -> ! {
    #[cfg(feature = "pipeline-rx")]
    let mut rx = critical_section::with(|cs| RECEIVER.borrow(cs).borrow_mut().take().unwrap());
    #[cfg(feature = "pipeline-rx")]
    let mut previous_trial = u32::MAX;
    #[cfg(feature = "phase3-batch")]
    let mut previous_episode = u32::MAX;
    #[allow(unused_mut)]
    let mut threshold = 32;
    loop {
        port::take_notification();
        let trial = TRIAL.load(Acquire);
        #[cfg(feature = "phase3-batch")]
        {
            let episode = EPISODE.load(Acquire);
            if episode != previous_episode {
                previous_trial = u32::MAX;
                previous_episode = episode;
            }
        }
        #[cfg(feature = "pipeline-rx")]
        if trial != previous_trial {
            if RX_AT[trial as usize].load(Acquire) == 0 {
                continue;
            }
            let commands = if cfg!(any(feature = "phase3-batch",
                all(feature = "phase2-sweep", not(feature = "phase2-migrate"))))
                && trial == 5 { 3 } else { 1 };
            for i in 0..commands {
                let mut frame = [0u8; 8];
                rx.read_bytes(&mut frame).unwrap();
                let limit = (if trial % 2 == 0 { 24 } else { 40 }) + 2*i;
                assert_eq!(frame, [b'R', b'X', b'0' + trial as u8, b'0'+limit/10,
                                   b'0'+limit%10, b'!', b'\r', b'\n']);
                threshold = u32::from(frame[3] - b'0') * 10 + u32::from(frame[4] - b'0');
            }
            previous_trial = trial;
        }
        while READY.load(Acquire) != 0 {
            #[cfg(feature = "phase2-migrate")]
            if !phase2_migrate::claim_uart() {
                break;
            }
            let model = take(&READY);
            let r = row(trial, model);
            let decision = r[2].load(Relaxed) | (u32::from(r[4].load(Relaxed) < threshold) << 7);
            r[6].store(decision, Relaxed);
            r[7].store(port::time(), Relaxed);
            if cfg!(any(feature = "phase3-batch",
                all(feature = "phase2-sweep", not(feature = "phase2-migrate"))))
                && matches!(trial, 0 | 2)
            {
                send_report(trial, model);
            } else {
                assert_eq!(QUEUED.fetch_or(1 << model, Release) & (1 << model), 0);
                #[cfg(feature = "phase2-migrate")]
                if phase2_migrate::placement(trial) == phase2_migrate::Placement::Dynamic {
                    port::notify_idlest(task(2), task(7));
                } else {
                    port::notify(task(2));
                }
                #[cfg(not(feature = "phase2-migrate"))]
                port::notify(task(2));
            }
        }
    }
}

extern "C" fn transmit() -> ! {
    loop {
        port::take_notification();
        let trial = TRIAL.load(Acquire);
        send_report(trial, take(&QUEUED));
    }
}

fn send_report(trial: u32, model: usize) {
    let mut uart = critical_section::with(|cs| UART.borrow(cs).borrow_mut().take().unwrap());
    const HEX: &[u8] = b"0123456789abcdef";
    let r = row(trial, model);
    let decision = r[6].load(Relaxed) as usize;
    let frame = [b'P', b'0'+trial as u8, b'0'+model as u8,
                 HEX[decision >> 4], HEX[decision & 15], b'!', b'\r', b'\n'];
    r[8].store(port::time(), Relaxed);
    let start = timer::get_cycle_count();
    assert_eq!(uart.write_bytes(&frame).unwrap(), frame.len());
    loop {
        // The shifter can still report idle while a newly queued byte is in
        // the FIFO. Use the same joint hardware test as ESP-IDF.
        let status = unsafe { &*esp_hal::peripherals::UART0::PTR }.status().read();
        if status.txfifo_cnt().bits() == 0 && status.st_utx_out().bits() == 0 {
            break;
        }
        assert!(timer::get_cycle_count().wrapping_sub(start) < 4_800_000);
    }
    r[9].store(port::time(), Relaxed);
    r[10].store(SEQUENCE.fetch_add(1, Relaxed)+1, Relaxed);
    critical_section::with(|cs| UART.borrow(cs).replace(Some(uart)));
    #[cfg(feature = "phase2-migrate")]
    phase2_migrate::finish_uart(trial, model);
    port::notify(task(0));
}

#[cfg(feature = "phase2-sweep")]
fn models(trial: u32) -> usize {
    if cfg!(feature = "phase2-migrate") && !cfg!(feature = "phase3-batch") { 3 }
    else { [1, 1, 2, 2, 3, 2, 3][trial as usize] }
}

#[cfg(not(feature = "phase2-sweep"))]
fn models(trial: u32) -> usize {
    2 + ((trial ^ (trial / 2)) & 1) as usize
}

fn run_episode() {
    let first = if cfg!(feature = "phase3-w7") { 6 } else { 0 };
    for trial in first..TRIALS {
        #[cfg(feature = "phase3-batch")]
        {
            RX_AT[trial as usize].store(0, Relaxed);
            phase2_migrate::prepare_trial(trial);
        }
        TRIAL.store(trial, Release);
        RELEASES[trial as usize].store(port::time(), Relaxed);
        #[cfg(feature = "pipeline-rx")]
        {
            rx_irq_enabled(true);
            unsafe { ets_printf(c"HEPHA ESP32 REQUEST %u\n".as_ptr(), trial) };
        }
        #[cfg(feature = "phase2-migrate")]
        phase2_migrate::release(trial);
        #[cfg(not(feature = "phase2-migrate"))]
        for model in 0..models(trial) {
            #[cfg(feature = "phase2-sweep")]
            if trial == 6 && model == 2 {
                port::sleep_ticks(12);
            }
            port::notify(task(3+model));
        }
        for _ in 0..models(trial) {
            port::take_notification();
        }
        assert_eq!(READY.load(Acquire) | QUEUED.load(Acquire), 0);
    }
}

fn report_episode(show_trace: bool) {
    let (events, overflow) = port::trace_len();
    let [pro, app] = port::ipis();
    let header = if cfg!(feature = "phase3-batch") {
        c"HEPHA ESP32 PHASE3 240000000 1000 %u %u %u %u\n"
    } else if cfg!(feature = "phase2-migrate") {
        c"HEPHA ESP32 MIGRATE 240000000 1000 %u %u %u %u\n"
    } else if cfg!(feature = "phase2-sweep") {
        c"HEPHA ESP32 PHASE2 240000000 1000 %u %u %u %u\n"
    } else {
        c"HEPHA ESP32 PIPELINE 240000000 1000 %u %u %u %u\n"
    };
    let events = if show_trace { events } else { 0 };
    unsafe { ets_printf(header.as_ptr(), pro, app, events as u32, overflow as u32) };
    let first = if cfg!(feature = "phase3-w7") { 6 } else { 0 };
    for trial in first..TRIALS {
        #[cfg(feature = "phase2-migrate")]
        phase2_migrate::write_witness(trial, models(trial));
        #[cfg(feature = "pipeline-rx")]
        unsafe {
            ets_printf(c"HEPHA ESP32 RX %u %u\n".as_ptr(), trial, RX_AT[trial as usize].load(Acquire))
        };
        for model in 0..models(trial) {
            let r = row(trial, model);
            let get = |i: usize| r[i].load(Relaxed);
            unsafe {
                ets_printf(c"HEPHA ESP32 FLOW %u %u %u %u %u %u %u %u %u %u %u %u %u %u\n".as_ptr(),
                           trial, model as u32, RELEASES[trial as usize].load(Relaxed),
                           get(0), get(1), get(2), get(3), get(4), get(5), get(6),
                           get(7), get(8), get(9), get(10));
            }
        }
    }
    for i in 0..events {
        let [stamp, core, kind, thread] = port::trace_event(i);
        unsafe { ets_printf(c"HEPHA ESP32 SWITCH %u %u %u %u\n".as_ptr(), stamp, core, kind, thread) };
    }
    unsafe { ets_printf(c"HEPHA ESP32 DONE %u\n".as_ptr(), SEQUENCE.load(Relaxed)) };
}

extern "C" fn supervise() -> ! {
    #[cfg(not(feature = "phase3-batch"))]
    {
        run_episode();
        report_episode(true);
    }
    #[cfg(feature = "phase3-batch")]
    {
        let opened = port::time();
        let mut episode = 0;
        loop {
            EPISODE.store(episode, Release);
            SEQUENCE.store(0, Relaxed);
            unsafe { ets_printf(c"HEPHA ESP32 EPISODE %u\n".as_ptr(), episode) };
            run_episode();
            report_episode(episode == 0);
            if episode == 0 {
                port::pause_trace();
            }
            episode += 1;
            let elapsed = port::time().wrapping_sub(opened);
            if (cfg!(feature = "phase3-endurance") && elapsed >= 1_800_000_000)
                || (!cfg!(feature = "phase3-endurance") && episode == 100)
            {
                port::report_stack_use();
                unsafe { ets_printf(c"HEPHA ESP32 BATCH-DONE %u %u\n".as_ptr(), episode, elapsed) };
                break;
            }
        }
    }
    port::idle()
}

#[esp_hal::main]
fn main() -> ! {
    let p = esp_hal::init(esp_hal::Config::default().with_cpu_clock(CpuClock::max()));
    let config = Config::default().with_rx_fifo_full_threshold(8);
    let uart = Uart::new(p.UART0, config).unwrap().with_tx(p.GPIO1);
    #[cfg(feature = "pipeline-rx")]
    let uart = {
        let mut uart = uart.with_rx(p.GPIO3);
        uart.set_interrupt_handler(receive_irq);
        uart.unlisten(UartInterrupt::RxFifoFull);
        uart
    };
    let (rx, uart) = uart.split();
    let ipi = SoftwareInterruptControl::new(p.SW_INTERRUPT);
    let camera_b_priority = if cfg!(feature = "phase2-migrate") { 10 } else { 12 };
    let audio_priority = if cfg!(feature = "phase2-migrate") { 8 } else { 11 };
    let roles = [port::spawn(0, supervise, 4096, 3), port::spawn(0, control, 2048, 8),
                 port::spawn(0, transmit, 2048, 9), port::spawn(0, first_camera, 4096, 11),
                 port::spawn(1, audio, 4096, audio_priority),
                 port::spawn(0, second_camera, 4096, camera_b_priority)];
    #[cfg(feature = "phase2-migrate")]
    {
        let app = [port::spawn(1, second_camera, 4096, camera_b_priority),
                   port::spawn(1, transmit, 2048, 9)];
        critical_section::with(|cs| APP_TASKS.borrow(cs).replace(Some(app)));
        phase2_migrate::init(unsafe { &mut *(&raw mut CAMERA_B) });
    }
    critical_section::with(|cs| {
        TASKS.borrow(cs).replace(Some(roles));
        UART.borrow(cs).replace(Some(uart));
        #[cfg(feature = "pipeline-rx")]
        RECEIVER.borrow(cs).replace(Some(rx));
        #[cfg(not(feature = "pipeline-rx"))]
        let _ = rx;
    });
    let irq = ipi.software_interrupt1;
    let mut cores = CpuControl::new(p.CPU_CTRL);
    // APP owns the bootstrap stack until its local ready queue is dispatched.
    let _guard = cores.start_app_core(unsafe { &mut *(&raw mut APP_STACK) },
                                     move || port::start_app(irq)).unwrap();
    let delay = esp_hal::delay::Delay::new();
    for _ in 0..1000 {
        if port::app_boot_step() == 3 {
            port::start_pro(ipi.software_interrupt0);
        }
        delay.delay_micros(500);
    }
    panic!("APP CPU did not come online")
}
