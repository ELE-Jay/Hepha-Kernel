//! Dispatch a resumable inference segment on the same core or its peer.

use core::{cell::RefCell, sync::atomic::{AtomicBool, AtomicU32, Ordering::*}};
use critical_section::Mutex;
use super::{ets_printf, mnist, phase2_sweep, port, publish, sample, task, RELEASES, TRIAL, TRIALS, WEIGHTS};
use port::inference::{Continuation, Plan, Quality, Status};

const SAVED: Continuation = Continuation { completed_units: 1,
    activation_bytes: size_of::<mnist::Workspace>() as u16 };
const MODEL_DUE_US: u32 = 350_000;
const REFINEMENT_BUDGET_US: u32 = 180_000;

static ARENA: Mutex<RefCell<Option<&'static mut mnist::Workspace>>> = Mutex::new(RefCell::new(None));
static STARTS: [AtomicU32; TRIALS as usize] = [const { AtomicU32::new(0) }; TRIALS as usize];
static FLIGHT: [AtomicU32; TRIALS as usize] = [const { AtomicU32::new(0) }; TRIALS as usize];
static A_RELEASE: [AtomicU32; TRIALS as usize] = [const { AtomicU32::new(0) }; TRIALS as usize];
static TX_ACTIVE: AtomicBool = AtomicBool::new(false);
static TX_CORE: [AtomicU32; TRIALS as usize*3] = [const { AtomicU32::new(0) }; TRIALS as usize*3];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Placement { Pro, App, Dynamic }

pub fn placement(trial: u32) -> Placement {
    [Placement::Pro, Placement::App, Placement::Dynamic][((trial + sample(trial)) % 3) as usize]
}

fn give(work: &'static mut mnist::Workspace) {
    critical_section::with(|cs| assert!(ARENA.borrow(cs).replace(Some(work)).is_none()));
}

fn take() -> &'static mut mnist::Workspace {
    critical_section::with(|cs| ARENA.borrow(cs).borrow_mut().take().unwrap())
}

pub fn init(work: &'static mut mnist::Workspace) {
    give(work);
}

pub fn release(trial: u32) {
    port::notify(task(4));
    port::notify(task(if placement(trial) == Placement::App { 6 } else { 5 }));
    if sample(trial) == 1 {
        port::sleep_ticks(90);
    }
    A_RELEASE[trial as usize].store(port::time(), Relaxed);
    port::notify(task(3));
}

pub fn camera() -> ! {
    loop {
        port::take_notification();
        let trial = TRIAL.load(Acquire);
        let index = trial as usize;
        let request = trial + 1;
        let mode = placement(trial);
        let moved_here = port::cpu() == 1 && mode == Placement::Dynamic;
        let mut work = if moved_here {
            let elapsed = port::resume_moved(request, SAVED).expect("valid resumed image owner");
            FLIGHT[index].store(elapsed+1, Relaxed);
            Some(take())
        } else {
            let start = port::time();
            STARTS[index].store(start, Relaxed);
            let deadline = RELEASES[index].load(Acquire).wrapping_add(MODEL_DUE_US);
            port::start_model(Plan { units: 2, early_exit_after: None, quality: Quality::Full }, deadline);
            let mut owned = Some(take());
            phase2_sweep::begin_image(owned.as_deref_mut().unwrap(), sample(trial), 2);
            if mode == Placement::Dynamic {
                if port::move_at_checkpoint(task(6), request, SAVED, REFINEMENT_BUDGET_US,
                                            || give(owned.take().unwrap()))
                {
                    continue;
                }
            } else {
                assert_eq!(port::model_boundary(1, None), Status::Refining);
            }
            owned
        };
        let result = work.as_deref_mut().unwrap().finish(WEIGHTS);
        assert_eq!(port::model_boundary(2, None), Status::Completed);
        give(work.take().unwrap());
        publish(trial, 2, STARTS[index].load(Relaxed), [result.label, result.digest, result.margin]);
    }
}

pub fn claim_uart() -> bool {
    !TX_ACTIVE.swap(true, AcqRel)
}

pub fn finish_uart(trial: u32, model: usize) {
    TX_CORE[trial as usize*3+model].store(port::cpu() as u32, Relaxed);
    assert!(TX_ACTIVE.swap(false, AcqRel));
    port::notify(task(1));
}

pub fn write_witness(trial: u32) {
    let index = trial as usize;
    unsafe {
        ets_printf(c"HEPHA ESP32 MOVE %u %u %u\n".as_ptr(), trial, FLIGHT[index].load(Relaxed),
                   A_RELEASE[index].load(Relaxed));
        for model in 0..3 {
            ets_printf(c"HEPHA ESP32 TXCORE %u %u %u\n".as_ptr(), trial, model,
                       TX_CORE[index*3+model as usize].load(Relaxed));
        }
    }
}
