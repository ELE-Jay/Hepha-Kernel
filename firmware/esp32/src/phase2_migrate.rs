//! Dispatch a resumable inference segment on the same core or its peer.

use core::{cell::RefCell, sync::atomic::{AtomicBool, AtomicU32, Ordering::*}};
use critical_section::Mutex;
use super::{ets_printf, mnist, phase2_sweep, port, publish, sample, task, RELEASES, TRIAL, TRIALS, WEIGHTS};
use port::inference::{Continuation, Plan, Quality, Status};

const TILED: bool = cfg!(feature = "phase3-continuation");
const UNITS: u16 = if TILED { 1 + mnist::FINE_FINAL_UNIT - mnist::EARLY_UNIT } else { 2 };

fn continuation(completed_units: u16) -> Continuation {
    Continuation { completed_units, activation_bytes: size_of::<mnist::Workspace>() as u16 }
}

fn remaining_budget(cursor: mnist::Cursor) -> u32 {
    if !TILED {
        return REFINEMENT_BUDGET_US;
    }
    // Apportion the measured first-block refinement budget by unfinished
    // work, retaining margin for the tiled implementation and short tails.
    let estimated = (u64::from(REFINEMENT_BUDGET_US) * u64::from(cursor.remaining_fine_macs()))
                    .div_ceil(u64::from(mnist::REFINEMENT_MACS)) as u32;
    estimated + 5_000
}
// The archived 109.437 ms refinement gets an additional 5.563 ms allowance.
const REFINEMENT_BUDGET_US: u32 = if cfg!(feature = "phase3-lookahead") { 115_000 } else { 180_000 };

type Arena = (&'static mut mnist::Workspace, Option<mnist::Cursor>);
static ARENA: Mutex<RefCell<Option<Arena>>> = Mutex::new(RefCell::new(None));
static MOVE_UNIT: [AtomicU32; TRIALS as usize] = [const { AtomicU32::new(0) }; TRIALS as usize];
#[cfg(feature = "phase3-runtime")]
static START_ON_APP: [AtomicBool; TRIALS as usize] =
    [const { AtomicBool::new(false) }; TRIALS as usize];
static STARTS: [AtomicU32; TRIALS as usize] = [const { AtomicU32::new(0) }; TRIALS as usize];
static FLIGHT: [AtomicU32; TRIALS as usize] = [const { AtomicU32::new(0) }; TRIALS as usize];
static A_RELEASE: [AtomicU32; TRIALS as usize] = [const { AtomicU32::new(0) }; TRIALS as usize];
#[cfg(feature = "phase3-late-target")]
pub const BACKGROUND_SPEECH_JOBS: u32 = 64;
#[cfg(feature = "phase3-late-target")]
static SPEECH_BURST: [AtomicU32; TRIALS as usize] =
    [const { AtomicU32::new(0) }; TRIALS as usize];

#[cfg(feature = "phase3-late-target")]
pub fn speech_burst(trial: u32, arena: &mut phase2_sweep::SpeechWorkspace, release: u32) {
    if !staggered(trial) {
        return;
    }
    let mut digest = 2_166_136_261u32;
    for i in 0..BACKGROUND_SPEECH_JOBS {
        let output = phase2_sweep::speech(arena, (sample(trial) + i) % 24, 6, release);
        for word in output {
            digest = (digest ^ word).wrapping_mul(16_777_619);
        }
    }
    SPEECH_BURST[trial as usize].store(digest, Release);
}

static TX_ACTIVE: AtomicBool = AtomicBool::new(false);
static TX_CORE: [AtomicU32; TRIALS as usize*3] = [const { AtomicU32::new(0) }; TRIALS as usize*3];

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Placement { Pro, App, Dynamic }

pub fn placement(trial: u32) -> Placement {
    if cfg!(feature = "phase3-batch") {
        return Placement::Dynamic;
    }
    [Placement::Pro, Placement::App, Placement::Dynamic][((trial + super::workload(trial)) % 3) as usize]
}

fn give(work: Arena) {
    critical_section::with(|cs| assert!(ARENA.borrow(cs).replace(Some(work)).is_none()));
}

fn take() -> Arena {
    critical_section::with(|cs| ARENA.borrow(cs).borrow_mut().take().unwrap())
}

pub fn init(work: &'static mut mnist::Workspace) {
    give((work, None));
}

#[cfg(feature = "phase3-placement-holdout")]
pub fn staggered(trial: u32) -> bool {
    super::workload(trial) == 1
}

#[cfg(feature = "phase3-placement-holdout")]
pub fn record_a_release(trial: u32) {
    A_RELEASE[trial as usize].store(port::registered_release(task(3)), Relaxed);
}

pub fn release(trial: u32) {
    #[cfg(all(feature = "phase3-lookahead", not(feature = "phase3-placement-holdout")))]
    {
        let delay = if !cfg!(feature = "phase3-batch") && sample(trial) == 1 { 90_000 } else { 0 };
        port::register_release(task(3), port::time().wrapping_add(delay), 150_000);
    }
    #[cfg(feature = "phase3-placement-holdout")]
    {
        let now = port::time();
        let delay = if staggered(trial) { 125_000 } else { 0 };
        port::schedule_release(task(3), now.wrapping_add(delay), 150_000);
        if staggered(trial) {
            port::schedule_release(task(4), now.wrapping_add(24_000), 45_000);
        } else {
            port::notify(task(4));
        }
        port::notify(task(if placement(trial) == Placement::App { 6 } else { 5 }));
    }
    #[cfg(feature = "phase3-batch")]
    {
        A_RELEASE[trial as usize].store(port::time(), Relaxed);
        for model in 0..super::models(trial) {
            if trial == 6 && model == 2 {
                port::sleep_ticks(12);
            }
            #[cfg(feature = "phase3-runtime")]
            if model == 2 {
                let release = RELEASES[trial as usize].load(Acquire);
                port::notify_model_start(task(5), task(6), task(3),
                    release.wrapping_add(phase2_sweep::image_deadline(trial, 0)),
                    release.wrapping_add(phase2_sweep::image_deadline(trial, 2)),
                    |on_peer| START_ON_APP[trial as usize].store(on_peer, Release));
                continue;
            }
            port::notify(task(3+model));
        }
    }
    #[cfg(not(any(feature = "phase3-batch", feature = "phase3-placement-holdout")))]
    {
        port::notify(task(4));
        port::notify(task(if placement(trial) == Placement::App { 6 } else { 5 }));
        if sample(trial) == 1 {
            port::sleep_ticks(90);
        }
        A_RELEASE[trial as usize].store(port::time(), Relaxed);
        port::notify(task(3));
    }
}

#[cfg(feature = "phase3-batch")]
pub fn prepare_trial(trial: u32) {
    FLIGHT[trial as usize].store(0, Relaxed);
}

pub fn camera() -> ! {
    'requests: loop {
        port::take_notification();
        let trial = TRIAL.load(Acquire);
        let index = trial as usize;
        #[cfg(feature = "phase3-batch")]
        let request = super::EPISODE.load(Acquire)*TRIALS + trial + 1;
        #[cfg(not(feature = "phase3-batch"))]
        let request = trial + 1;
        let mode = placement(trial);
        let source = port::cpu() == 0;
        #[cfg(feature = "phase3-runtime")]
        let direct = START_ON_APP[index].load(Acquire);
        #[cfg(not(feature = "phase3-runtime"))]
        let direct = false;
        let moved_here = !source && mode == Placement::Dynamic && !direct;
        let resumed_unit = if moved_here { MOVE_UNIT[index].load(Acquire) as u16 } else { 0 };
        let (mut work, mut cursor) = if moved_here {
            let elapsed = port::resume_moved(request, continuation(resumed_unit)).expect("valid resumed image owner");
            FLIGHT[index].store(elapsed+1, Relaxed);
            let (workspace, cursor) = take();
            (Some(workspace), cursor.unwrap())
        } else {
            STARTS[index].store(port::time(), Relaxed);
            let due = phase2_sweep::image_deadline(super::workload(trial), 2);
            let deadline = RELEASES[index].load(Acquire).wrapping_add(due);
            port::start_model(Plan { units: UNITS, early_exit_after: None, quality: Quality::Full }, deadline);
            let (workspace, saved) = take();
            assert!(saved.is_none());
            let cursor = phase2_sweep::begin_image(workspace, sample(trial), 2);
            (Some(workspace), cursor)
        };
        let result = loop {
            let unit = 1 + cursor.completed() - mnist::EARLY_UNIT;
            if unit > resumed_unit {
                if mode == Placement::Dynamic && source {
                    if port::move_at_checkpoint(task(6), request, continuation(unit),
                        remaining_budget(cursor), || {
                            give((work.take().unwrap(), Some(cursor)));
                            MOVE_UNIT[index].store(u32::from(unit), Release);
                        })
                    {
                        continue 'requests;
                    }
                } else {
                    assert_eq!(port::model_boundary(unit, None), Status::Refining);
                }
            }
            let workspace = work.as_deref_mut().unwrap();
            if !TILED {
                break workspace.finish(WEIGHTS);
            }
            if let Some(output) = workspace.step_fine(WEIGHTS, &mut cursor) {
                break output;
            }
        };
        assert_eq!(port::model_boundary(UNITS, None), Status::Completed);
        give((work.take().unwrap(), None));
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

pub fn write_witness(trial: u32, models: usize) {
    let index = trial as usize;
    unsafe {
        ets_printf(c"HEPHA ESP32 MOVE %u %u %u\n".as_ptr(), trial, FLIGHT[index].load(Relaxed),
                   A_RELEASE[index].load(Relaxed));
        #[cfg(feature = "phase3-continuation")]
        ets_printf(c"HEPHA ESP32 MOVE-UNIT %u %u\n".as_ptr(), trial, MOVE_UNIT[index].load(Relaxed));
        #[cfg(feature = "phase3-late-target")]
        if staggered(trial) {
            ets_printf(c"HEPHA ESP32 SPEECH-BURST %u %u %u\n".as_ptr(), trial,
                       BACKGROUND_SPEECH_JOBS, SPEECH_BURST[index].load(Acquire));
        }
        #[cfg(feature = "phase3-runtime")]
        if models == 3 {
            ets_printf(c"HEPHA ESP32 STARTCORE %u %u\n".as_ptr(), trial,
                       u32::from(START_ON_APP[index].load(Relaxed)));
        }
        for model in 0..models {
            ets_printf(c"HEPHA ESP32 TXCORE %u %u %u\n".as_ptr(), trial, model as u32,
                       TX_CORE[index*3+model].load(Relaxed));
        }
    }
}
