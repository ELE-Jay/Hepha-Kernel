//! Fixed-affinity execution of the Phase II image and spoken-digit models.

#[path = "../../src/spoken_digits.rs"]
mod spoken_digits;

use super::{mnist, port, WEIGHTS};
use port::inference::{Plan, Quality, Status};

const IMAGE_PIXELS: usize = 784;
const IMAGES: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/phase2-images.bin"));
const HEAD: &[u8; mnist::EXIT_HEAD_BYTES] = include_bytes!(concat!(env!("OUT_DIR"), "/mnist-exit-head.bin"));
const MARGIN: u32 = u32::from_le_bytes(*include_bytes!(concat!(env!("OUT_DIR"), "/phase2-margin.bin")));
const VOICE: &[u8; spoken_digits::PARAMETER_BYTES] =
    include_bytes!(concat!(env!("OUT_DIR"), "/speech-parameters.bin"));
const SPECTROGRAMS: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/speech-inputs.bin"));
const VOICE_MARGIN: u32 = u32::from_le_bytes(*include_bytes!(concat!(env!("OUT_DIR"), "/speech-margin.bin")));

pub use spoken_digits::Workspace as SpeechWorkspace;

pub fn begin_image(workspace: &mut mnist::Workspace, sample: u32, model: usize) -> mnist::Cursor {
    let offset = (sample as usize + usize::from(model == 2)) * IMAGE_PIXELS;
    workspace.begin_pixels(WEIGHTS, IMAGES[offset..][..IMAGE_PIXELS].try_into().unwrap())
}

pub fn image_deadline(workload: u32, model: usize) -> u32 {
    if workload == 6 && model == 0 { 175_000 }
    else if cfg!(feature = "phase3-overload") && workload == 6 && model == 2 { 70_000 }
    else { 350_000 }
}

pub fn vision(workspace: &mut mnist::Workspace, sample: u32, workload: u32, model: usize, release: u32)
    -> mnist::Prediction
{
    let gated = model == 0;
    let deadline = image_deadline(workload, model);
    port::start_model(Plan { units: 2, early_exit_after: gated.then_some(1),
        quality: if gated { Quality::MinimumMargin(MARGIN) } else { Quality::Full } },
        release.wrapping_add(deadline));
    begin_image(workspace, sample, model);
    let candidate = gated.then(|| mnist::early_prediction(&workspace.exit_features(), HEAD));
    match port::model_boundary(1, candidate.as_ref().map(|p| p.margin)) {
        Status::EarlyExited => candidate.unwrap(),
        Status::Refining => {
            let output = workspace.finish(WEIGHTS);
            assert_eq!(port::model_boundary(2, None), Status::Completed);
            output
        }
        _ => panic!("image deadline elapsed"),
    }
}

pub fn speech(workspace: &mut SpeechWorkspace, sample: u32, workload: u32, release: u32) -> [u32; 3] {
    let gated = workload != 6;
    let deadline = if workload != 6 { 350_000 }
                   else if cfg!(feature = "phase3-overload") { 2_000 }
                   else { 40_000 };
    port::start_model(Plan { units: 2, early_exit_after: gated.then_some(1),
        quality: if gated { Quality::MinimumMargin(VOICE_MARGIN) } else { Quality::Full } },
        release.wrapping_add(deadline));
    let offset = sample as usize * spoken_digits::FEATURES;
    let early = workspace.early(SPECTROGRAMS[offset..][..spoken_digits::FEATURES].try_into().unwrap(), VOICE);
    let result = match port::model_boundary(1, gated.then_some(early.margin)) {
        Status::EarlyExited => early,
        Status::Refining => {
            let output = workspace.refine(VOICE);
            assert_eq!(port::model_boundary(2, None), Status::Completed);
            output
        }
        _ => panic!("speech deadline elapsed"),
    };
    [result.label, result.digest, result.margin]
}
