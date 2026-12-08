//! The same Rust graphs for the native FreeRTOS control.

#![no_std]

#[path = "../../src/acoustic.rs"]
mod acoustic;
#[path = "../../src/mnist.rs"]
mod mnist;
#[cfg(feature = "phase2-models")]
mod phase2_ffi;

use acoustic::{Layer, Network};
use core::{panic::PanicInfo, sync::atomic::{AtomicBool, Ordering}};

static mut VISUAL: mnist::Workspace = mnist::Workspace::new();
static mut VISUAL_SECOND: mnist::Workspace = mnist::Workspace::new();
static mut SOUND: acoustic::Workspace = acoustic::Workspace::new();
static SOUND_BUSY: AtomicBool = AtomicBool::new(false);
static VISUAL_BUSY: AtomicBool = AtomicBool::new(false);
static VISUAL_SECOND_BUSY: AtomicBool = AtomicBool::new(false);

const NETWORK: Network = include!(concat!(env!("HEPHA_TINYML_DIR"), "/asc-network.rs"));
const AUDIO: &[u8; acoustic::INPUT_BYTES * acoustic::INPUTS] =
    include_bytes!(concat!(env!("HEPHA_TINYML_DIR"), "/asc-inputs.bin"));
const WEIGHTS: &[u8; mnist::WEIGHTS_BYTES] =
    include_bytes!(concat!(env!("HEPHA_TINYML_DIR"), "/mnist-weights.bin"));
const IMAGES: &[u8; mnist::IMAGES_BYTES] =
    include_bytes!(concat!(env!("HEPHA_TINYML_DIR"), "/mnist-images.bin"));

unsafe extern "C" {
    fn abort() -> !;
}

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    // Link the baseline's normal ESP-IDF abort handler.
    unsafe { abort() }
}

/// The caller provides exclusive writable storage for three u32 words.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hepha_replay_model(kind: u32, index: u32, out: *mut [u32; 3]) {
    assert!(kind < 3);
    let scores = if kind != 1 {
        let (workspace, busy) = if kind == 0 {
            (&raw mut VISUAL, &VISUAL_BUSY)
        } else {
            (&raw mut VISUAL_SECOND, &VISUAL_SECOND_BUSY)
        };
        assert!(!busy.swap(true, Ordering::Acquire));
        let result = unsafe { &mut *workspace }.predict(WEIGHTS, IMAGES, index).unwrap();
        busy.store(false, Ordering::Release);
        [result.label, result.digest, result.margin]
    } else {
        assert!(index < acoustic::INPUTS as u32);
        let offset = index as usize * acoustic::INPUT_BYTES;
        let input = &AUDIO[offset..][..acoustic::INPUT_BYTES];
        assert!(!SOUND_BUSY.swap(true, Ordering::Acquire));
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
        [label as u32, digest, margin]
    };
    unsafe { out.write(scores) };
}
