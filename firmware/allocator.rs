//! The STM32F407 board reserves a 32 KiB kernel heap in CCM.

use buddy_system_allocator::Heap;
use core::alloc::{GlobalAlloc, Layout};
use core::cell::RefCell;
use core::ptr::{self, NonNull};
use cortex_m::interrupt::{self, Mutex};
#[cfg(feature = "phase2-resources")]
use core::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[cfg(feature = "phase2-resources")]
static HIGH: AtomicUsize = AtomicUsize::new(0);

struct KernelHeap(Mutex<RefCell<Heap<16>>>);

// Allocations and reclamation serialize with IRQs on this single-core board.
unsafe impl GlobalAlloc for KernelHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        interrupt::free(|cs| {
            let mut heap = self.0.borrow(cs).borrow_mut();
            let address = heap.alloc(layout).map_or(ptr::null_mut(), NonNull::as_ptr);
            #[cfg(feature = "phase2-resources")]
            HIGH.fetch_max(heap.stats_alloc_actual(), Relaxed);
            address
        })
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        interrupt::free(|cs| {
            let ptr = unsafe { NonNull::new_unchecked(ptr) };
            self.0.borrow(cs).borrow_mut().dealloc(ptr, layout);
        });
    }
}

#[global_allocator]
static HEAP: KernelHeap = KernelHeap(Mutex::new(RefCell::new(Heap::empty())));

unsafe extern "C" {
    static mut __rust_heap_start: u8;
    static mut __rust_heap_end: u8;
}

// Called once with interrupts disabled, before any thread is allocated.
pub fn init_heap() {
    let start = (&raw mut __rust_heap_start) as usize;
    let end = (&raw mut __rust_heap_end) as usize;
    interrupt::free(|cs| unsafe { HEAP.0.borrow(cs).borrow_mut().init(start, end - start) });
}

#[cfg(feature = "phase2-resources")]
pub fn occupancy() -> (usize, usize, usize) {
    interrupt::free(|cs| {
        let heap = HEAP.0.borrow(cs).borrow();
        (heap.stats_alloc_actual(), HIGH.load(Relaxed), heap.stats_total_bytes())
    })
}
