//! Run the first image model inside an existing Cortex-M task protection domain.

use core::{cell::Cell, sync::atomic::{AtomicU32, Ordering::Relaxed}};
use cortex_m::interrupt::{self, Mutex};
use hepha_kernel::{self as kernel, Mailbox, Thread,
    user::{self, InferenceCommand, InferenceOp, MailboxGrant}};
use super::{FINAL_UNIT, HEAD, INPUTS, MODEL, MODEL_IN, PIXELS, case, image_a_gated, mnist, row};

#[repr(C)]
struct Private {
    activation: mnist::Workspace,
    command: InferenceCommand,
    sentinel: u32,
}

const CANARY: u32 = 0x4149_3353;
const ARENA: usize = 8192;
const WAIT: u32 = user::WAIT_FOREVER;
static RESULTS: Mailbox = Mailbox::new();
static CHECKS: Mailbox = Mailbox::new();
static THE_ARENA: Mutex<Cell<Option<usize>>> = Mutex::new(Cell::new(None));
static PROBE: Mutex<Cell<Option<user::Task>>> = Mutex::new(Cell::new(None));
static PROBE_SENT: Mutex<Cell<bool>> = Mutex::new(Cell::new(false));

const PROTECTION_WORDS: usize = if cfg!(feature = "phase3-ipc-timing") { 16 } else { 12 };
#[used]
#[unsafe(no_mangle)]
static HEPHA_PHASE3_PROTECTION: [AtomicU32; PROTECTION_WORDS] =
    [const { AtomicU32::new(0) }; PROTECTION_WORDS];

fn add(field: usize, value: u32) {
    HEPHA_PHASE3_PROTECTION[field].fetch_add(value, Relaxed);
}

pub fn spawn() -> Thread {
    let mut config = user::Config::new(4096);
    config.arena_bytes = ARENA;
    config.inference_workspace = size_of::<mnist::Workspace>() as u16;
    config.mailboxes[0] = Some(MailboxGrant::Receive(&MODEL_IN[0]));
    config.mailboxes[1] = Some(MailboxGrant::Send(&RESULTS));
    config.mailboxes[2] = Some(MailboxGrant::Send(&CHECKS));
    let task = user::spawn(classify, config, 12).unwrap();
    interrupt::free(|cs| THE_ARENA.borrow(cs).set(task.arena_address()));
    task.thread()
}

pub fn spawn_probe() {
    let base = interrupt::free(|cs| THE_ARENA.borrow(cs).get().unwrap());
    let mut config = user::Config::new(1024);
    config.argument = (base + core::mem::offset_of!(Private, sentinel)) as u32;
    let task = user::spawn(write_probe, config, 6).unwrap();
    interrupt::free(|cs| PROBE.borrow(cs).set(Some(task)));
}

extern "C" fn write_probe(_: user::Arena, canary: u32) {
    user::wait_notification();
    // Dedicated permission fixture. Its supervised target is a private sentinel.
    unsafe { (canary as *mut u32).write_volatile(0) };
}

pub fn trigger_probe() {
    let probe = interrupt::free(|cs| {
        if PROBE_SENT.borrow(cs).replace(true) { None } else { PROBE.borrow(cs).get() }
    });
    if let Some(task) = probe {
        kernel::notify(task.thread()).unwrap();
    }
}

extern "C" fn classify(mut arena: user::Arena, _: u32) {
    let base = arena.bytes().as_mut_ptr();
    // This freshly allocated private region is zeroed, aligned and large enough.
    // Every field of Private has a valid all-zero representation.
    let private = unsafe { &mut *base.cast::<Private>() };
    private.sentinel = CANARY;
    loop {
        let trial = user::receive(0, WAIT).unwrap() as usize;
        let sample = case(trial);
        let cmd = &mut private.command;
        cmd.token = (trial*3+1) as u32;
        cmd.unit = 0;
        cmd.margin = u32::MAX;
        let mut checks = 0;
        let on_stack = *cmd;
        if user::inference(InferenceOp::Claim, &on_stack) == Err(user::Error::Invalid) {
            checks |= 1;
        }
        assert_eq!(user::send(3, 0), Err(user::Error::Denied));
        checks |= 2;
        cmd.token = user::inference(InferenceOp::Claim, cmd).unwrap();
        cmd.token ^= 1;
        assert_eq!(user::inference(InferenceOp::Begin, cmd), Err(user::Error::Denied));
        checks |= 4;
        cmd.token ^= 1;
        #[cfg(feature = "phase3-ipc-timing")]
        let before = user::inference(InferenceOp::Clock, cmd).unwrap();
        let start = user::inference(InferenceOp::Clock, cmd).unwrap();
        let mut cursor = private.activation.prepare(INPUTS[sample*PIXELS..][..PIXELS].try_into().unwrap());
        let (mut pauses, mut largest) = (0, 0);
        let result = loop {
            cmd.unit = u32::from(cursor.completed());
            if user::inference(InferenceOp::Begin, cmd) == Err(user::Error::TimedOut) {
                break None;
            }
            let complete = if cfg!(feature = "phase3-fine") {
                private.activation.step_fine(MODEL, &mut cursor)
            } else {
                private.activation.step(MODEL, &mut cursor)
            };
            let candidate = (image_a_gated(trial) && cursor.completed() == mnist::EARLY_UNIT)
                .then(|| mnist::early_prediction(&private.activation.exit_features(), HEAD));
            cmd.unit = u32::from(cursor.completed());
            cmd.margin = candidate.as_ref().map_or(u32::MAX, |p| p.margin);
            let packed = user::inference(InferenceOp::Checkpoint, cmd).unwrap();
            largest = largest.max(packed >> 3);
            match packed & 7 {
                0 => (),
                1 => {
                    if user::inference(InferenceOp::Resume, cmd).unwrap() == 4 {
                        break None;
                    }
                    assert_eq!(user::inference(InferenceOp::Resume, cmd), Err(user::Error::Invalid));
                    checks |= 8;
                    pauses += 1;
                }
                2 => break candidate,
                3 => break complete,
                4 => break None,
                _ => unreachable!(),
            }
        };
        let end = user::inference(InferenceOp::Clock, cmd).unwrap();
        user::inference(InferenceOp::Finish, cmd).unwrap();
        assert_eq!(user::inference(InferenceOp::Resume, cmd), Err(user::Error::Denied));
        checks |= 16;
        assert_eq!(private.sentinel, CANARY);
        let [label, digest, margin] = result.map_or([u32::MAX, 0, 0], |p| [p.label, p.digest, p.margin]);
        for value in [start, end, label, digest, margin, u32::from(cursor.completed()), pauses, largest] {
            user::send(1, value).unwrap();
        }
        user::send(2, checks).unwrap();
        #[cfg(feature = "phase3-ipc-timing")]
        user::send(2, start.wrapping_sub(before)).unwrap();
    }
}

pub fn collect(trial: usize) {
    for cell in &row(trial)[8..16] {
        cell.store(RESULTS.receive(), Relaxed);
    }
    let checks = CHECKS.receive();
    assert_eq!(checks & 23, 23);
    #[cfg(feature = "phase3-ipc-timing")]
    {
        let cycles = CHECKS.receive();
        add(12, 1);
        add(13, cycles);
        HEPHA_PHASE3_PROTECTION[14].fetch_max(cycles, Relaxed);
        let minimum = &HEPHA_PHASE3_PROTECTION[15];
        let prior = minimum.load(Relaxed);
        minimum.store(if prior == 0 { cycles } else { prior.min(cycles) }, Relaxed);
    }
    add(2, 1);
    add(3, u32::from(checks & 8 != 0));
    add(4, u32::from(row(trial)[13].load(Relaxed) == u32::from(mnist::EARLY_UNIT)));
    add(5, u32::from(row(trial)[13].load(Relaxed) == u32::from(FINAL_UNIT)));
    add(6, u32::from(row(trial)[10].load(Relaxed) == u32::MAX));
}

pub fn finish() {
    let probe = interrupt::free(|cs| PROBE.borrow(cs).get().unwrap());
    let user::Exit::Fault { kind: user::Fault::Memory, status, address: Some(address) } =
        user::outcome(probe).unwrap() else { panic!("independent permission check did not fault") };
    let base = interrupt::free(|cs| THE_ARENA.borrow(cs).get().unwrap());
    assert_eq!(address, (base + core::mem::offset_of!(Private, sentinel)) as u32);
    assert_eq!(status, 0x82);
    for (i, value) in [(0, 0x4850_5033), (1, 0x444f_4e45), (7, status), (8, address),
                       (9, ARENA as u32), (10, size_of::<mnist::Workspace>() as u32), (11, CANARY)]
    {
        HEPHA_PHASE3_PROTECTION[i].store(value, Relaxed);
    }
}
