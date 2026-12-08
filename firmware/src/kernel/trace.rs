//! Bounded hardware event capture for the Cortex-M research firmware.

use core::sync::atomic::{AtomicU32, Ordering::Relaxed};
use cortex_m::{interrupt, peripheral::DWT};

use super::Thread;

const WORDS: usize = 3;
const HEADER: usize = 4;
const CAPACITY: usize = if cfg!(feature = "phase3-protected") {
    7168
} else if cfg!(feature = "phase2-resources") {
    6400
} else if cfg!(feature = "phase2-unified") {
    5760
} else if cfg!(feature = "sensor-replay") {
    1472
} else if cfg!(feature = "vision-replay") {
    512
} else {
    4096
};
const MAGIC: u32 = 0x4854_5231;
const NO_TASK: u32 = 255;

#[repr(u8)]
#[derive(Clone, Copy)]
pub enum Kind {
    Ready = 1,
    Dispatch = 2,
    Preempt = 3,
    Block = 4,
    Resume = 5,
    ThreadExit = 6,
    Release = 7,
    Finish = 8,
    StageBegin = 9,
    StageEnd = 10,
    Handoff = 11,
    WireQueue = 12,
    WireStart = 13,
    DmaComplete = 14,
    WireComplete = 15,
    IrqEnter = 16,
    IrqExit = 17,
    OperatorBegin = 18,
    OperatorEnd = 19,
    EarlyExit = 20,
    SuspendInference = 21,
    ResumeInference = 22,
    CancelInference = 23,
    #[cfg(feature = "phase2-resources")]
    SensorSample = 24,
}

#[used]
#[unsafe(no_mangle)]
#[cfg_attr(any(feature = "sensor-replay", feature = "vision-sram"),
           unsafe(link_section = ".sensor_trace"))]
static HEPHA_COORDINATION_TRACE: [AtomicU32; HEADER + WORDS * CAPACITY] =
    [const { AtomicU32::new(0) }; HEADER + WORDS * CAPACITY];

/// The SRAM-loaded firmware must initialize the header of its NOLOAD trace.
#[cfg(any(feature = "sensor-replay", feature = "vision-sram"))]
pub fn initialize() {
    interrupt::free(|_| {
        for word in &HEPHA_COORDINATION_TRACE[..HEADER] {
            word.store(0, Relaxed);
        }
    });
}

pub fn start() {
    interrupt::free(|_| {
        let trace = &HEPHA_COORDINATION_TRACE;
        assert_eq!(trace[0].load(Relaxed), 0);
        trace[3].store(DWT::cycle_count(), Relaxed);
        trace[0].store(MAGIC, Relaxed);
    });
}

pub fn stop() {
    interrupt::free(|_| {
        HEPHA_COORDINATION_TRACE[0].store(MAGIC + 1, Relaxed);
    });
}

fn record(kind: Kind, subject: u32, value: u32) {
    interrupt::free(|_| {
        let trace = &HEPHA_COORDINATION_TRACE;
        if trace[0].load(Relaxed) != MAGIC {
            return;
        }
        let index = trace[1].load(Relaxed) as usize;
        if index == CAPACITY {
            trace[2].fetch_add(1, Relaxed);
            return;
        }
        let offset = HEADER + index * WORDS;
        let cycle = DWT::cycle_count().wrapping_sub(trace[3].load(Relaxed));
        trace[offset].store(cycle, Relaxed);
        // Bits 16..23 hold the physical core ID (zero on Cortex-M4).
        trace[offset + 1].store((kind as u32) | (subject << 8), Relaxed);
        trace[offset + 2].store(value, Relaxed);
        trace[1].store(index as u32 + 1, Relaxed);
    });
}

pub fn task(kind: Kind, thread: Thread, value: u32) {
    record(kind, thread.index() as u32, value);
}

pub fn wire(kind: Kind, value: u32) {
    record(kind, NO_TASK, value);
}

pub fn irq<T>(vector: u32, operation: impl FnOnce() -> T) -> T {
    record(Kind::IrqEnter, NO_TASK, vector);
    let output = operation();
    record(Kind::IrqExit, NO_TASK, vector);
    output
}
