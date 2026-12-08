//! Two independent Rust Q7 engines for the Cortex-M native RTOS controls.

#![no_std]
#[allow(dead_code)]
#[path = "../../src/mnist.rs"]
mod mnist;

use core::panic::PanicInfo;

const WEIGHTS: &[u8; mnist::WEIGHTS_BYTES] =
    include_bytes!(concat!(env!("HEPHA_PHASE2_EXIT_DIR"), "/mnist-weights.bin"));
const HEAD: &[u8; mnist::EXIT_HEAD_BYTES] =
    include_bytes!(concat!(env!("HEPHA_PHASE2_EXIT_DIR"), "/mnist-exit-head.bin"));
const INPUTS: &[u8] = include_bytes!(concat!(env!("HEPHA_PHASE2_EXIT_DIR"), "/phase2-images.bin"));
const MARGIN: u32 = u32::from_le_bytes(
    *include_bytes!(concat!(env!("HEPHA_PHASE2_EXIT_DIR"), "/phase2-margin.bin")));

struct Model {
    work: mnist::Workspace,
    cursor: Option<mnist::Cursor>,
    generation: u32,
    gated: bool,
}

impl Model {
    const fn new() -> Self {
        Self { work: mnist::Workspace::new(), cursor: None, generation: 0, gated: false }
    }
}

static mut MODELS: [Model; 2] = [const { Model::new() }; 2];

unsafe extern "C" {
    fn hepha_native_failure(code: u32) -> !;
}

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    unsafe { hepha_native_failure(109) }
}

/// Each native worker exclusively owns its own model slot for the request.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hepha_image_begin(slot: usize, generation: u32, input: usize, gated: u32) {
    assert!(slot < 2 && gated <= 1);
    let model = unsafe { &mut *(&raw mut MODELS).cast::<Model>().add(slot) };
    assert!(model.cursor.is_none() && generation > model.generation);
    model.generation = generation;
    model.gated = gated != 0;
    model.cursor = Some(model.work.prepare(INPUTS[input*784..][..784].try_into().unwrap()));
}

/// Run one legal tile and preserve the next cursor for the native worker.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn hepha_image_step(slot: usize, generation: u32, out: *mut [u32; 3]) -> u32 {
    assert!(slot < 2);
    let model = unsafe { &mut *(&raw mut MODELS).cast::<Model>().add(slot) };
    assert_eq!(generation, model.generation);
    let cursor = model.cursor.as_mut().unwrap();
    let full = model.work.step(WEIGHTS, cursor);
    let early = (model.gated && cursor.completed() == mnist::EARLY_UNIT)
        .then(|| mnist::early_prediction(&model.work.exit_features(), HEAD))
        .filter(|prediction| prediction.margin >= MARGIN);
    if let Some(prediction) = early.or(full) {
        let units = u32::from(cursor.completed());
        model.cursor = None;
        unsafe { out.write([prediction.label, prediction.digest, prediction.margin]) };
        units
    } else {
        0
    }
}
