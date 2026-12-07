#![no_std]

mod panic;

use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

static COUNT: AtomicU32 = AtomicU32::new(0);

#[cfg(not(startup_hook))]
#[unsafe(no_mangle)]
pub extern "C" fn add(increment: u32) -> u32 {
    let total = COUNT.load(Relaxed).wrapping_add(increment);
    COUNT.store(total, Relaxed);
    total
}

#[cfg(not(startup_hook))]
#[unsafe(no_mangle)]
pub extern "C" fn sum3(a: u32, b: u32, c: u32) -> u32 {
    a.wrapping_add(b).wrapping_add(c)
}

#[cfg(startup_hook)]
#[unsafe(no_mangle)]
pub extern "C" fn __post_instantiate() -> u32 {
    COUNT.store(1, Relaxed);
    COUNT.load(Relaxed)
}
