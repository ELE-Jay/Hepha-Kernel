//! Two ready inference jobs publish independently to a single DMA UART.

use core::{cell::Cell, sync::atomic::{AtomicU32, Ordering::SeqCst}};
use cortex_m::{interrupt::{self, Mutex}, peripheral::DWT};
use hepha_kernel::{self as kernel, Mailbox, Thread, meldrt::{
    BranchCost, Job, ReadyPair, Transition, meldrt_joint_choose_incremental,
    meldrt_joint_incremental_branch_lookahead, meldrt_joint_peer_release_order,
    meldrt_joint_report_progress_order, meldrt_joint_transition,
}};

use crate::{model, uart_dma::TxDma, wire::{self, Record}};

pub const START_WIRE: u32 = u32::MAX;
const CLOSE: u32 = u32::MAX;
const FRAME_US: u32 = 695;
const REPORT_MAX: usize = 3;
const PEER_COUNT: usize = 2;
const FRAMES: usize = REPORT_MAX + PEER_COUNT;
// Three inputs in each policy mode, with a mix of immediate and timer releases.
const SEEDS: [u32; 3] = [1, 3, 2];
const TRIALS: usize = 2 * SEEDS.len();
const HEADER: usize = 13;
const PROGRESS: usize = HEADER + FRAMES * 5;
const FIELDS: usize = PROGRESS + 4;
const REPORT_DUE: u32 = 9_000;
const PEER_DUE: u32 = 4_000;
const CPU_MARGIN_US: u32 = 30;
const PREFIX_MODELS: u32 = 2;
const MIN_TIMER_RELEASE_CYCLES: u32 = 200 * 84;

#[used]
#[unsafe(no_mangle)]
static HEPHA_MULTIMODEL_CONTROL: [AtomicU32; TRIALS * FIELDS] =
    [const { AtomicU32::new(0) }; TRIALS * FIELDS];

static REPORT: Mailbox = Mailbox::new();
static PEER: Mailbox = Mailbox::new();
static WIRE: Mailbox = Mailbox::new();
static PEER_THREAD: Mutex<Cell<Option<Thread>>> = Mutex::new(Cell::new(None));
static ORIGIN: AtomicU32 = AtomicU32::new(0);
static UNIT: AtomicU32 = AtomicU32::new(0);
static TIMED_TRIAL: AtomicU32 = AtomicU32::new(0);
static TX_UNTIL_US: AtomicU32 = AtomicU32::new(0);
static QUEUED_FRAMES: AtomicU32 = AtomicU32::new(0);
static CURRENT: AtomicU32 = AtomicU32::new(0);

fn put(trial: usize, field: usize, value: u32) {
    HEPHA_MULTIMODEL_CONTROL[trial * FIELDS + field].store(value, SeqCst);
}

fn get(trial: usize, field: usize) -> u32 {
    HEPHA_MULTIMODEL_CONTROL[trial * FIELDS + field].load(SeqCst)
}

fn elapsed() -> u32 {
    DWT::cycle_count().wrapping_sub(ORIGIN.load(SeqCst))
}

fn usec() -> u32 {
    elapsed().div_ceil(84)
}

fn release_peer(trial: usize) {
    put(trial, 5, elapsed().max(1));
    assert!(PEER.send(trial as u32));
}

pub fn tick() {
    let pending = TIMED_TRIAL.load(SeqCst);
    if pending != 0 && elapsed() >= MIN_TIMER_RELEASE_CYCLES {
        TIMED_TRIAL.store(0, SeqCst);
        release_peer((pending - 1) as usize);
    }
}

pub fn run(sender: &Mailbox) {
    assert_eq!(wire::service_us(8), FRAME_US);
    let elapsed_max = (1..=8).map(|seed| {
        let start = DWT::cycle_count();
        core::hint::black_box(model::refine(seed));
        DWT::cycle_count().wrapping_sub(start).div_ceil(84)
    }).max().unwrap();
    UNIT.store(elapsed_max + CPU_MARGIN_US, SeqCst);
    kernel::spawn(report, 3072, 14).unwrap();
    let peer = kernel::spawn(peer, 3072, 15).unwrap();
    interrupt::free(|cs| PEER_THREAD.borrow(cs).set(Some(peer)));
    for trial in 0..TRIALS {
        let seed = SEEDS[trial % SEEDS.len()];
        let adaptive = trial >= SEEDS.len();
        let timed = trial % SEEDS.len() == 2;
        if timed {
            // Release the next peer on the following tick, during the long job.
            kernel::sleep(1);
        }
        put(trial, 0, seed);
        put(trial, 1, u32::from(adaptive));
        put(trial, 2, u32::from(timed));
        put(trial, 12, UNIT.load(SeqCst));
        CURRENT.store(trial as u32, SeqCst);
        TX_UNTIL_US.store(0, SeqCst);
        assert_eq!(QUEUED_FRAMES.load(SeqCst), 0);
        interrupt::free(|_| {
            ORIGIN.store(DWT::cycle_count(), SeqCst);
            assert!(sender.send(START_WIRE));
            assert!(REPORT.send(trial as u32));
            if timed {
                TIMED_TRIAL.store(trial as u32 + 1, SeqCst);
            } else {
                release_peer(trial);
            }
        });
        kernel::take_notification();
        kernel::take_notification();
        assert!(WIRE.send(CLOSE));
        kernel::take_notification();
        put(trial, 11, elapsed());
    }
}

fn snapshot(report_calls: u32, report_cpu_us: u32, report_serial_us: u32) -> ReadyPair {
    let now_us = usec();
    ReadyPair {
        report: Job { cpu_us: report_cpu_us, serial_us: report_serial_us, deadline_us: REPORT_DUE },
        peer: Job {
            cpu_us: PEER_COUNT as u32 * UNIT.load(SeqCst),
            serial_us: PEER_COUNT as u32 * FRAME_US,
            deadline_us: PEER_DUE,
        },
        now_us,
        serial_ready_us: TX_UNTIL_US.load(SeqCst).max(now_us)
            + QUEUED_FRAMES.load(SeqCst) * FRAME_US,
        frame_us: FRAME_US,
        prefer_peer_on_tie: 0,
        observed_cpu_us: 0,
        report_invocations: report_calls,
        peer_invocations: PEER_COUNT as u32,
        background_us: 0,
        reserve_margin_us: CPU_MARGIN_US,
    }
}

fn can_dispatch(trial: usize) -> bool {
    get(trial, 1) == 1 && get(trial, 5) != 0 && get(trial, 6) == 0
}

fn dispatch_peer(trial: usize, event: u32) {
    let peer = interrupt::free(|cs| PEER_THREAD.borrow(cs).get()).unwrap();
    let stamp = elapsed();
    assert!(kernel::handoff(peer));
    put(trial, 7, event);
    put(trial, 8, stamp);
}

fn transition(trial: usize, state: u32, event: u32, branch: u32, request: u32) -> i32 {
    meldrt_joint_transition(Transition {
        state, event, branch, epoch: trial as u32 + 1, request_epoch: request,
        elapsed_us: usec(), deadline_us: REPORT_DUE,
    })
}

extern "C" fn report() -> ! {
    let supervisor = crate::supervisor_thread();
    loop {
        let trial = REPORT.receive() as usize;
        let seed = get(trial, 0);
        let unit = UNIT.load(SeqCst);
        let prefix = PREFIX_MODELS * unit;
        let long = BranchCost { cpu_us: REPORT_MAX as u32 * unit, serial_us: REPORT_MAX as u32 * FRAME_US };
        if can_dispatch(trial) {
            let plans = snapshot(REPORT_MAX as u32, prefix + long.cpu_us, long.serial_us);
            if meldrt_joint_incremental_branch_lookahead(
                plans, prefix, BranchCost { cpu_us: 0, serial_us: FRAME_US }, long,
                0, REPORT_MAX as u32,
            ) == 1 {
                dispatch_peer(trial, 1);
            }
        }
        let prefix_start = elapsed();
        let mut prefix_hash = 0;
        for part in 0..PREFIX_MODELS {
            prefix_hash ^= model::refine(seed + 97 * part);
        }
        let branch = u32::from(model::classify(seed) & 0x7fff_ffff < 2000);
        let origin = trial as u32 + 1;
        assert_eq!(transition(trial, 0, 0, branch, origin + 1), -1);
        let published = transition(trial, 0, 0, branch, origin);
        assert_eq!(published, 1);
        assert_eq!(transition(trial, published as u32, 0, branch, origin), -3);
        let running = transition(trial, published as u32, 1, branch, origin);
        assert_eq!(running, 2);
        let count = if branch == 0 { 1 } else { REPORT_MAX };
        put(trial, 3, prefix_start);
        put(trial, 4, elapsed());
        put(trial, 9, branch);
        put(trial, 10, prefix_hash);
        if can_dispatch(trial) {
            let tail = snapshot(count as u32, branch * count as u32 * unit, count as u32 * FRAME_US);
            if meldrt_joint_choose_incremental(tail) == 1 {
                dispatch_peer(trial, 2);
            }
        }
        for index in 0..count {
            let start = elapsed();
            let digest = if branch == 0 {
                prefix_hash
            } else {
                model::refine(seed + 1000 + index as u32)
            };
            let observed = (elapsed() - start).div_ceil(84).max(1);
            if index + 1 == count {
                assert_eq!(transition(trial, running as u32, 2, branch, origin), 3);
            }
            publish(trial, index, digest);
            if can_dispatch(trial) && index + 1 < count {
                let mut full = snapshot(count as u32, count as u32 * unit, count as u32 * FRAME_US);
                full.observed_cpu_us = observed;
                let release = meldrt_joint_peer_release_order(full, index as u32 + 1, full.now_us + unit);
                let progress = meldrt_joint_report_progress_order(full, index as u32 + 1, observed);
                assert!((0..=2).contains(&release) && (0..=1).contains(&progress));
                put(trial, PROGRESS, get(trial, PROGRESS) + 1);
                put(trial, PROGRESS + 1, observed);
                put(trial, PROGRESS + 2, release as u32);
                put(trial, PROGRESS + 3, progress as u32);
                if release == 1 || progress == 1 {
                    dispatch_peer(trial, 3);
                }
            }
        }
        kernel::notify(supervisor).unwrap();
    }
}

extern "C" fn peer() -> ! {
    let supervisor = crate::supervisor_thread();
    loop {
        let trial = PEER.receive() as usize;
        put(trial, 6, elapsed());
        let seed = get(trial, 0);
        for index in 0..PEER_COUNT {
            // A second inference stream uses its own inputs and publishes each result.
            publish(trial, REPORT_MAX + index, model::refine(seed + 2000 + index as u32));
        }
        kernel::notify(supervisor).unwrap();
    }
}

fn publish(trial: usize, slot: usize, digest: u32) {
    put(trial, HEADER + 5 * slot, digest);
    put(trial, HEADER + 5 * slot + 1, elapsed());
    interrupt::free(|_| {
        QUEUED_FRAMES.fetch_add(1, SeqCst);
        assert!(WIRE.send(slot as u32));
    });
}

pub fn send_round(uart: &mut TxDma) {
    let trial = CURRENT.load(SeqCst) as usize;
    let mut payloads = [[0u8; 8]; FRAMES];
    let due = |slot| if slot < REPORT_MAX { REPORT_DUE } else { PEER_DUE };
    let mut pending = [false; FRAMES];
    let mut close = false;
    loop {
        if !pending.contains(&true) && close {
            return;
        }
        let mut next = if pending.contains(&true) { WIRE.try_receive() } else { Some(WIRE.receive()) };
        while let Some(raw) = next {
            if raw == CLOSE {
                close = true;
            } else {
                let slot = raw as usize;
                assert!(!pending[slot]);
                pending[slot] = true;
                payloads[slot][..4].copy_from_slice(&[0xb1, trial as u8, slot as u8, 4]);
                payloads[slot][4..].copy_from_slice(&get(trial, HEADER + 5 * slot).to_le_bytes());
            }
            next = WIRE.try_receive();
        }
        let mut candidates: [Option<Record<'_>>; FRAMES] = core::array::from_fn(|slot| {
            pending[slot].then_some(Record {
                bytes: &payloads[slot], due_us: due(slot),
                ticket: get(trial, HEADER + 5 * slot + 1),
            })
        });
        if !pending.contains(&true) {
            continue;
        }
        let start = ORIGIN.load(SeqCst);
        let (slot, record) = wire::select_next(&mut candidates, start, FRAME_US).unwrap();
        assert!(QUEUED_FRAMES.fetch_sub(1, SeqCst) > 0);
        TX_UNTIL_US.store(usec() + FRAME_US, SeqCst);
        let transfer = uart.send(record.bytes);
        TX_UNTIL_US.store(0, SeqCst);
        let offset = HEADER + 5 * slot;
        put(trial, offset + 2, transfer.start.wrapping_sub(start));
        put(trial, offset + 3, transfer.dma_done.wrapping_sub(start));
        put(trial, offset + 4, transfer.wire_done.wrapping_sub(start));
        pending[slot] = false;
    }
}
