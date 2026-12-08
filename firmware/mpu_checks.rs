#![no_std]
#![no_main]

use core::{arch::{asm, global_asm}, panic::PanicInfo, sync::atomic::{AtomicU32, Ordering::SeqCst}};
use cortex_m::{asm as cpu, interrupt, peripheral::{scb::SystemHandler, syst::SystClkSource}};
use cortex_m_rt::{entry, exception, ExceptionFrame};
use hepha_kernel::{self as kernel, Mailbox, Thread, user};
use stm32f4xx_hal::{pac, prelude::*};

mod allocator;
#[allow(dead_code)] // This image uses the shared classifier without refinement.
mod model;

const MAGIC: u32 = 0x4d50_5533;
const DONE: u32 = 0x444f_4e45;
const READY_A: u32 = 0x5244_5931;
const READY_B: u32 = 0x5244_5932;
const FP_A: u32 = 0x4650_3031;
const FP_B: u32 = 0x4650_3032;
const RESUME_FP: u32 = 0x4650_0055;
const CANARY_A: u32 = 0x51af_0011;
const CANARY_B: u32 = 0x51af_0022;
const TRUSTED_CANARY: u32 = 0x51af_ee00;
const SEED_A: u32 = 3;
const SEED_B: u32 = 5;
const GUARD_STACK: usize = 1024;

static OUT_A: Mailbox = Mailbox::new();
static OUT_B: Mailbox = Mailbox::new();
static IN: Mailbox = Mailbox::new();
static EMPTY: Mailbox = Mailbox::new();
static mut KERNEL_WORD: u32 = TRUSTED_CANARY;

#[used]
#[unsafe(no_mangle)]
static HEPHA_TASK_MPU_CONTROL: [AtomicU32; 32] = [const { AtomicU32::new(0) }; 32];

unsafe extern "C" {
    fn hepha_user_fp_check(value: u32, wait: extern "C" fn()) -> u32;
}

fn put(index: usize, value: u32) {
    HEPHA_TASK_MPU_CONTROL[index].store(value, SeqCst);
}

fn privilege_bit() -> u32 {
    let control: u32;
    unsafe { asm!("mrs {}, control", out(reg) control, options(nomem, nostack, preserves_flags)) };
    control & 1
}

extern "C" fn fp_pause_a() {
    user::send(0, FP_A).unwrap();
    assert_eq!(user::receive(1, user::WAIT_FOREVER), Ok(RESUME_FP));
}

extern "C" fn fp_pause_b() {
    user::send(0, FP_B).unwrap();
    assert_eq!(user::receive(1, 2), Err(user::Error::TimedOut));
}

extern "C" fn report(mut arena: user::Arena, seed: u32) {
    assert_eq!(privilege_bit(), 1);
    assert_eq!(arena.bytes().len(), 128);
    let word = arena.bytes().as_mut_ptr().cast::<u32>();
    assert_eq!(unsafe { word.read_volatile() }, 0);
    unsafe { word.write_volatile(CANARY_A) };
    assert_eq!(user::send(1, 1), Err(user::Error::Denied));
    assert_eq!(user::receive(0, 0), Err(user::Error::Denied));
    assert_eq!(user::send(u32::MAX, 1), Err(user::Error::Denied));
    assert_eq!(user::sleep(u32::MAX), Err(user::Error::Invalid));
    user::send(0, READY_A).unwrap();
    let value = user::receive(1, user::WAIT_FOREVER).unwrap();
    assert_eq!(value, seed);
    assert_eq!(privilege_bit(), 1);
    let fp = unsafe { hepha_user_fp_check(1.25_f32.to_bits(), fp_pause_a) };
    assert_eq!(fp, 1.25_f32.to_bits());
    assert_eq!(unsafe { word.read_volatile() }, CANARY_A);
    user::send(0, crate::model::classify(value)).unwrap();
    user::send(0, unsafe { word.read_volatile() }).unwrap();
}

extern "C" fn peer(mut arena: user::Arena, seed: u32) {
    assert_eq!(privilege_bit(), 1);
    assert_eq!(arena.bytes().len(), 64);
    let word = arena.bytes().as_mut_ptr().cast::<u32>();
    assert_eq!(unsafe { word.read_volatile() }, 0);
    unsafe { word.write_volatile(CANARY_B) };
    user::send(0, READY_B).unwrap();
    user::wait_notification();
    assert_eq!(user::receive(1, 0), Err(user::Error::TimedOut));
    let fp = unsafe { hepha_user_fp_check(3.5_f32.to_bits(), fp_pause_b) };
    assert_eq!(fp, 3.5_f32.to_bits());
    assert_eq!(privilege_bit(), 1);
    assert_eq!(unsafe { word.read_volatile() }, CANARY_B);
    user::yield_now();
    user::send(0, crate::model::classify(seed)).unwrap();
    user::send(0, unsafe { word.read_volatile() }).unwrap();
}

extern "C" fn denied_store(_: user::Arena, address: u32) {
    let canary = address as *mut u32;
    // The supervisor supplies a dedicated canary address for this permission test.
    unsafe { canary.write_volatile(0) };
}

extern "C" fn denied_read(_: user::Arena, address: u32) {
    let canary = address as *const u32;
    core::hint::black_box(unsafe { canary.read_volatile() });
}

extern "C" fn guard_check(_: user::Arena, _: u32) {
    let local = 0u32;
    let local_address = core::hint::black_box((&raw const local).addr());
    let guard = (local_address & !(GUARD_STACK - 1)) as *const u32;
    core::hint::black_box(unsafe { guard.read_volatile() });
}

fn config(supervisor: Thread, stack: usize, arena: usize, argument: u32) -> user::Config {
    let mut config = user::Config::new(stack);
    config.arena_bytes = arena;
    config.argument = argument;
    config.completion = Some(supervisor);
    config
}

fn fault(slot: usize, bad: user::Task, expected: Option<u32>) {
    kernel::take_notification();
    let Some(user::Exit::Fault { kind, status, address: Some(address) }) = user::outcome(bad) else {
        panic!("expected a contained user memory fault");
    };
    assert_eq!(kind, user::Fault::Memory);
    assert_eq!(status, 0x82);
    assert_eq!(address, expected.unwrap_or(address & !(GUARD_STACK as u32 - 1)));
    assert_eq!(kernel::notify(bad.thread()), Err(kernel::NotifyError::InvalidThread));
    for (index, value) in [kind as u32, status, address, expected.unwrap_or(address)].into_iter().enumerate() {
        put(16 + 4 * slot + index, value);
    }
}

extern "C" fn supervisor() -> ! {
    let supervisor = kernel::current_thread().unwrap();
    assert_eq!(privilege_bit(), 0);
    assert!(matches!(user::spawn(report, config(supervisor, 768, 0, 0), 12),
                      Err(user::SpawnError::InvalidConfig)));
    assert!(matches!(user::spawn(report, config(supervisor, 1024, 63, 0), 12),
                      Err(user::SpawnError::InvalidConfig)));
    let mut a = config(supervisor, 2048, 128, SEED_A);
    a.mailboxes[0] = Some(user::MailboxGrant::Send(&OUT_A));
    a.mailboxes[1] = Some(user::MailboxGrant::Receive(&IN));
    let mut b = config(supervisor, 1024, 64, SEED_B);
    b.mailboxes[0] = Some(user::MailboxGrant::Send(&OUT_B));
    b.mailboxes[1] = Some(user::MailboxGrant::Receive(&EMPTY));
    let report = user::spawn(report, a, 12).unwrap();
    let peer = user::spawn(peer, b, 12).unwrap();
    let a_addr = report.arena_address().unwrap() as u32;
    let b_addr = peer.arena_address().unwrap() as u32;
    assert_ne!(a_addr, b_addr);
    put(10, a_addr);
    put(11, b_addr);
    assert_eq!(OUT_A.receive(), READY_A);
    assert_eq!(OUT_B.receive(), READY_B);
    // Let both positives enter their blocking receive before testing the domains.
    kernel::sleep(1);
    put(2, 1);

    let bad = user::spawn(denied_store, config(supervisor, 1024, 0, a_addr), 10).unwrap();
    fault(0, bad, Some(a_addr));
    put(2, 3);
    let bad = user::spawn(denied_read, config(supervisor, 1024, 0, b_addr), 10).unwrap();
    fault(1, bad, Some(b_addr));
    put(2, 7);
    let bad = user::spawn(guard_check, config(supervisor, GUARD_STACK, 0, 0), 10).unwrap();
    fault(2, bad, None);
    put(2, 15);
    let kernel_address = (&raw mut KERNEL_WORD).expose_provenance() as u32;
    put(12, kernel_address);
    let bad = user::spawn(denied_store, config(supervisor, 1024, 0, kernel_address), 10).unwrap();
    fault(3, bad, Some(kernel_address));
    assert_eq!(unsafe { (&raw const KERNEL_WORD).read_volatile() }, TRUSTED_CANARY);
    put(2, 31);

    assert!(IN.send(SEED_A));
    kernel::notify(peer.thread()).unwrap();
    assert_eq!(OUT_A.receive(), FP_A);
    assert_eq!(OUT_B.receive(), FP_B);
    put(13, RESUME_FP);
    assert!(IN.send(RESUME_FP));
    let a_prediction = OUT_A.receive();
    let a_word = OUT_A.receive();
    let b_prediction = OUT_B.receive();
    let b_word = OUT_B.receive();
    for _ in 0..2 {
        kernel::take_notification();
    }
    assert_eq!(user::outcome(report), Some(user::Exit::Returned));
    assert_eq!(user::outcome(peer), Some(user::Exit::Returned));
    assert_eq!((a_prediction, b_prediction), (model::classify(SEED_A), model::classify(SEED_B)));
    assert_eq!((a_word, b_word), (CANARY_A, CANARY_B));
    put(4, a_prediction);
    put(5, b_prediction);
    put(6, a_word);
    put(7, b_word);
    put(8, unsafe { (&raw const KERNEL_WORD).read_volatile() });
    let mpu_control = unsafe { (0xe000_ed94 as *const u32).read_volatile() };
    assert_eq!(mpu_control, 0);
    assert_eq!(privilege_bit(), 0);
    put(9, mpu_control);
    put(2, 0x7f);
    put(1, DONE);
    loop {
        cpu::wfi();
    }
}

#[entry]
fn start() -> ! {
    interrupt::disable();
    put(0, MAGIC);
    let dp = pac::Peripherals::take().unwrap();
    let mut cp = cortex_m::Peripherals::take().unwrap();
    let clocks = dp.RCC.constrain().cfgr.sysclk(84.MHz()).pclk1(42.MHz()).freeze();
    put(3, clocks.sysclk().to_Hz());
    unsafe {
        cp.SCB.set_priority(SystemHandler::PendSV, 0xff);
        cp.SCB.set_priority(SystemHandler::SysTick, 0x80);
    }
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
    kernel::tick()
}

#[exception]
unsafe fn HardFault(frame: &ExceptionFrame) -> ! {
    stop(0x4641_554c, frame.pc())
}

#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    stop(0x5041_4e49, info.location().map_or(0, |location| location.line()))
}

fn stop(reason: u32, context: u32) -> ! {
    interrupt::disable();
    put(14, context);
    put(1, reason);
    loop {
        cpu::wfi();
    }
}

global_asm!(
    ".syntax unified",
    ".thumb",
    ".fpu fpv4-sp-d16",
    ".section .text.hepha_user_fp_check,\"ax\",%progbits",
    ".global hepha_user_fp_check",
    ".thumb_func",
    "hepha_user_fp_check:",
    "push {{r4, lr}}",
    "vpush {{s16-s17}}",
    "vmov s16, r0",
    "blx r1",
    "vmov r0, s16",
    "vpop {{s16-s17}}",
    "pop {{r4, pc}}",
);
