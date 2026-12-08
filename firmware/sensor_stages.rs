//! Feed actual TFLM operator returns into the native Rust scheduler.

use core::{cell::RefCell, sync::atomic::Ordering::Relaxed};
use cortex_m::interrupt::{self, Mutex};
use hepha_kernel::{self as kernel, Thread, coordination as co};

use super::{HEPHA_SENSOR_WITNESS, HZ, stage_offset};

include!(concat!(env!("OUT_DIR"), "/priors.rs"));

pub const ACOUSTIC_FIRST: u32 = 20;
pub const MOTION_FIRST: u32 = 21;
pub const STAGE_AWARE: u32 = 22;
const HZ_PER_US: u32 = HZ / 1_000_000;
const DEADLINE_US: [u32; 2] = [12_000, 46_000];
const OPS: [&[u32]; 2] = [&[11, 13, 14, 14, 15], &[12, 13, 11, 13, 14, 14, 15]];

#[derive(Clone, Copy)]
struct Invocation {
    worker: Thread,
    ticket: co::Ticket,
    row: usize,
    operators: usize,
}

static ACTIVE: Mutex<RefCell<[Option<Invocation>; 2]>> = Mutex::new(RefCell::new([None; 2]));

pub fn configure(mode: u32) {
    assert!(matches!(mode, ACOUSTIC_FIRST | MOTION_FIRST | STAGE_AWARE));
    co::configure(co::Platform {
        cycles_per_tick: HZ / 1000,
        cycles_per_uart_byte: (HZ * 10).div_ceil(115_200),
        handoff_cost_cycles: 40 * HZ_PER_US,
        maximum_handoff_ticks: 12,
    });
}

pub fn release(worker: Thread, model: usize, row: usize, source: u32) {
    let aware = HEPHA_SENSOR_WITNESS[4].load(Relaxed) == STAGE_AWARE;
    let ticket = co::release_from_interrupt(worker, co::Request {
        id: row as u32 + 1,
        work: co::Work::Inference { model: model as u16 + 1, instance: source as u16 },
        deadline_cycles: DEADLINE_US[model] * HZ_PER_US,
        cpu_budget_cycles: PRIOR_US[model] * HZ_PER_US,
        result_bytes: 0,
        depends_on: None,
        policy: if aware { co::Policy::StageAware } else { co::Policy::Fixed },
    }).unwrap();
    interrupt::free(|cs| {
        let mut active = ACTIVE.borrow(cs).borrow_mut();
        assert!(active[model].replace(Invocation { worker, ticket, row, operators: 0 }).is_none());
    });
}

pub fn begin(model: usize) {
    let invocation = interrupt::free(|cs| ACTIVE.borrow(cs).borrow()[model].unwrap());
    co::begin(invocation.ticket, 0).unwrap();
}

pub fn finish(model: usize) {
    let invocation = interrupt::free(|cs| ACTIVE.borrow(cs).borrow_mut()[model].take().unwrap());
    assert_eq!(invocation.operators, OPS[model].len());
    co::finish(invocation.ticket).unwrap();
}

#[unsafe(no_mangle)]
extern "C" fn layer_completed(operator: u32, entered: u32, left: u32) {
    let worker = kernel::current_thread().unwrap();
    let (model, current) = interrupt::free(|cs| {
        let mut active = ACTIVE.borrow(cs).borrow_mut();
        let (model, current) = active.iter_mut().enumerate()
            .find_map(|(model, slot)| slot.as_mut().filter(|job| job.worker == worker)
                      .map(|job| (model, job))).expect("active TFLM invocation");
        let previous = *current;
        current.operators += 1;
        (model, previous)
    });
    let index = current.operators;
    assert!(left >= entered && OPS[model].get(index) == Some(&operator));
    let offset = stage_offset() + (current.row * 7 + index) * 3;
    for (word, value) in HEPHA_SENSOR_WITNESS[offset..].iter().zip([operator, entered, left]) {
        word.store(value, Relaxed);
    }
    let last = index + 1 == OPS[model].len();
    let remaining = if last {
        0
    } else if model == 1 {
        PRIOR_US[index + 2] * HZ_PER_US
    } else {
        PRIOR_US[0] * HZ_PER_US
    };
    let boundary = if model == 1 && !last { co::Boundary::MayHandoff } else { co::Boundary::KeepRunning };
    co::checkpoint(current.ticket, co::Progress {
        stage: index as u16, completed_units: index as u16 + 1,
        remaining_cpu_cycles: remaining, pending_result_bytes: 0, boundary,
    }).unwrap();
    if !last {
        co::begin(current.ticket, index as u16 + 1).unwrap();
    }
}
