//! A bounded newlib heap for an external inference runtime.

use core::sync::atomic::{AtomicU32, Ordering::Relaxed};

const WORDS: usize = if cfg!(feature = "vision-replay") { 4096 } else { 1024 };
#[cfg_attr(feature = "vision-sram", unsafe(link_section = ".vision_heap"))]
static mut HEAP: [u64; WORDS] = [0; WORDS];
static BREAK: AtomicU32 = AtomicU32::new(0);

#[cfg(feature = "vision-sram")]
pub fn initialize() {
    // Reset the uninitialized SRAM reservation before the engine takes it.
    unsafe { (&raw mut HEAP).cast::<u8>().write_bytes(0, WORDS * 8) };
}

#[unsafe(no_mangle)]
extern "C" fn _sbrk(delta: i32) -> *mut u8 {
    cortex_m::interrupt::free(|_| {
        let previous = BREAK.load(Relaxed);
        let Some(next) = previous.checked_add_signed(delta).filter(|&end| end <= (WORDS * 8) as u32)
        else {
            return usize::MAX as *mut u8;
        };
        BREAK.store(next, Relaxed);
        // This permanent byte range belongs exclusively to the C allocator.
        (&raw mut HEAP).cast::<u8>().wrapping_add(previous as usize)
    })
}
