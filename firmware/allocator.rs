//! The Rust heap occupies a dedicated CCM region on F407.

use buddy_system_allocator::LockedHeap;
use core::alloc::{GlobalAlloc, Layout};
use cortex_m::interrupt;

pub const HEAP_SIZE: usize = 32 * 1024;

struct KernelHeap(LockedHeap<32>);

// Kernel paths can allocate with interrupts masked, including ready-queue
// insertions. Mask interrupts before locking so an ISR cannot reenter the heap.
unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        interrupt::free(|_| unsafe { self.0.alloc(layout) })
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        interrupt::free(|_| unsafe { self.0.dealloc(ptr, layout) });
    }
}

#[global_allocator]
static HEAP: KernelHeap = KernelHeap(LockedHeap::empty());

unsafe extern "C" {
    static mut __rust_heap_start: u8;
}

// Called exactly once, before kernel allocation or interrupt enable.
pub fn init_heap() {
    let start = (&raw mut __rust_heap_start) as usize;
    unsafe { HEAP.0.lock().init(start, HEAP_SIZE) };
}
