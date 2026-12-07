#![no_std]

#[path = "../model.rs"]
mod model;
mod panic;

#[unsafe(no_mangle)]
pub extern "C" fn classify(seed: u32) -> u32 {
    model::classify(seed)
}

#[unsafe(no_mangle)]
pub extern "C" fn refine(seed: u32) -> u32 {
    model::refine(seed)
}
