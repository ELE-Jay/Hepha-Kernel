//! Native worker bindings for the frozen Phase II image and speech graphs.

#[allow(dead_code)]
#[path = "../../src/kernel/inference.rs"]
mod inference;
#[path = "../../src/spoken_digits.rs"]
mod spoken_digits;

use core::sync::atomic::{AtomicBool, Ordering};
use inference::{Execution, Plan, Quality, Status};
use super::mnist;

const WEIGHTS: &[u8; mnist::WEIGHTS_BYTES] =
    include_bytes!(concat!(env!("HEPHA_PHASE2_EXIT_DIR"), "/mnist-weights.bin"));
const IMAGES: &[u8] = include_bytes!(concat!(env!("HEPHA_PHASE2_EXIT_DIR"), "/phase2-images.bin"));
const HEAD: &[u8; mnist::EXIT_HEAD_BYTES] =
    include_bytes!(concat!(env!("HEPHA_PHASE2_EXIT_DIR"), "/mnist-exit-head.bin"));
const IMAGE_MARGIN: u32 = u32::from_le_bytes(
    *include_bytes!(concat!(env!("HEPHA_PHASE2_EXIT_DIR"), "/phase2-margin.bin")));
const VOICE: &[u8; spoken_digits::PARAMETER_BYTES] =
    include_bytes!(concat!(env!("HEPHA_PHASE2_SPEECH_DIR"), "/speech-parameters.bin"));
const SPECTROGRAMS: &[u8] = include_bytes!(concat!(env!("HEPHA_PHASE2_SPEECH_DIR"), "/speech-inputs.bin"));
const VOICE_MARGIN: u32 = u32::from_le_bytes(
    *include_bytes!(concat!(env!("HEPHA_PHASE2_SPEECH_DIR"), "/speech-margin.bin")));

struct Job {
    state: Option<Execution>,
    generation: u32,
    sample: usize,
    gated: bool,
    unit: u16,
}

impl Job {
    const fn new() -> Self {
        Self { state: None, generation: 0, sample: 0, gated: false, unit: 0 }
    }
}

static ACTIVE: [AtomicBool; 3] = [const { AtomicBool::new(false) }; 3];
static mut JOBS: [Job; 3] = [const { Job::new() }; 3];
static mut CAMERA_A: mnist::Workspace = mnist::Workspace::new();
static mut CAMERA_B: mnist::Workspace = mnist::Workspace::new();
static mut SPEECH: spoken_digits::Workspace = spoken_digits::Workspace::new();

fn with_job<R>(kind: usize, f: impl FnOnce(&mut Job) -> R) -> R {
    let busy = &ACTIVE[kind];
    assert!(!busy.swap(true, Ordering::Acquire));
    // The busy flag grants access to this distinct job slot and arena.
    let job = unsafe { &mut *(&raw mut JOBS).cast::<Job>().add(kind) };
    let result = f(job);
    busy.store(false, Ordering::Release);
    result
}

#[unsafe(no_mangle)]
pub extern "C" fn hepha_matched_begin(kind: u32, generation: u32, sample: u32, gated: u32) {
    with_job(kind as usize, |job| {
        assert!(generation > job.generation && job.state.is_none() && gated <= 1);
        let margin = if kind == 1 { VOICE_MARGIN } else { IMAGE_MARGIN };
        let gated = gated != 0;
        let mut state = Execution::admit(Plan {
            units: 2,
            early_exit_after: gated.then_some(1),
            quality: if gated { Quality::MinimumMargin(margin) } else { Quality::Full },
        }).unwrap();
        state.start(false).unwrap();
        *job = Job { state: Some(state), generation, sample: sample as usize, gated, unit: 0 };
    });
}

/// Returns zero at the refinement boundary, one for early exit or two for completion.
/// The native caller exclusively owns the three-word output buffer.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hepha_matched_step(kind: u32, generation: u32, out: *mut [u32; 3]) -> u32 {
    with_job(kind as usize, |job| {
        assert_eq!(job.generation, generation);
        let unit = job.unit + 1;
        let score = if kind == 1 {
            let work = unsafe { &mut *(&raw mut SPEECH) };
            let p = if unit == 1 {
                let offset = job.sample * spoken_digits::FEATURES;
                work.early(SPECTROGRAMS[offset..][..spoken_digits::FEATURES].try_into().unwrap(), VOICE)
            } else {
                work.refine(VOICE)
            };
            Some([p.label, p.digest, p.margin])
        } else {
            let arena = if kind == 0 { &raw mut CAMERA_A } else { &raw mut CAMERA_B };
            let work = unsafe { &mut *arena };
            if unit == 1 {
                let offset = (job.sample + usize::from(kind == 2)) * 784;
                work.begin_pixels(WEIGHTS, IMAGES[offset..][..784].try_into().unwrap());
                job.gated.then(|| {
                    let p = mnist::early_prediction(&work.exit_features(), HEAD);
                    [p.label, p.digest, p.margin]
                })
            } else {
                let p = work.finish(WEIGHTS);
                Some([p.label, p.digest, p.margin])
            }
        };
        let state = job.state.as_mut().unwrap();
        let margin = (job.gated && unit == 1).then(|| score.unwrap()[2]);
        let stage = state.checkpoint(unit, margin, 0, false).unwrap();
        job.unit = unit;
        if stage == Status::Refining {
            // The frame contains only the continuation index. The arena remains private.
            let continuation = inference::Continuation {
                completed_units: unit,
                activation_bytes: if kind == 1 { size_of::<spoken_digits::Workspace>() as u16 }
                                  else { size_of::<mnist::Workspace>() as u16 },
            };
            state.suspend(continuation).unwrap();
            return 0;
        }
        job.state = None;
        unsafe { out.write(score.unwrap()) };
        if stage == Status::EarlyExited { 1 } else { 2 }
    })
}

#[unsafe(no_mangle)]
pub extern "C" fn hepha_matched_resume(kind: u32, generation: u32) {
    with_job(kind as usize, |job| {
        assert_eq!(job.generation, generation);
        let state = job.state.as_mut().unwrap();
        let saved = inference::Continuation {
            completed_units: job.unit,
            activation_bytes: if kind == 1 { size_of::<spoken_digits::Workspace>() as u16 }
                              else { size_of::<mnist::Workspace>() as u16 },
        };
        assert_eq!(state.resume(saved, false), Ok(Status::Refining));
        assert_eq!(state.start(false), Ok(Status::Running));
    });
}
