//! STM32 UART queue dispatch using the MeldRT record policy.

use cortex_m::peripheral::DWT;
use hepha_kernel::meldrt::{FRAME_SLOTS, FrameSet, WireCosts, meldrt_joint_record_stream};
use stm32f4xx_hal::{pac, prelude::*, serial::Tx};

pub const BAUD: u32 = 115_200;
const CYCLES_PER_US: u32 = 84;

#[derive(Clone, Copy)]
pub struct Record<'a> {
    pub bytes: &'a [u8],
    pub due_us: u32,
    pub ticket: u32,
}

fn service_us(bytes: &[u8]) -> u32 {
    (bytes.len() as u32 * 10_000_000).div_ceil(BAUD)
}

fn wall_us(release: u32) -> u32 {
    DWT::cycle_count().wrapping_sub(release).div_ceil(CYCLES_PER_US)
}

pub fn transmit_next(
    uart: &mut Tx<pac::USART2, u8>,
    pending: &mut [Option<Record<'_>>],
    release: u32,
    guard_us: u32,
) -> Option<(usize, u32)> {
    assert!(pending.len() <= FRAME_SLOTS);
    let mut frames = FrameSet {
        ready: 0,
        due_us: [u32::MAX; FRAME_SLOTS],
        ticket: [0; FRAME_SLOTS],
    };
    let mut costs = WireCosts { now_us: wall_us(release), remaining_us: [0; FRAME_SLOTS] };
    for (slot, record) in pending.iter().enumerate() {
        if let Some(record) = record {
            frames.ready |= 1 << slot;
            frames.due_us[slot] = record.due_us;
            frames.ticket[slot] = record.ticket;
            costs.remaining_us[slot] = service_us(record.bytes);
        }
    }
    let order = meldrt_joint_record_stream(frames, costs, guard_us);
    // A queue entry contains one frame, including when the policy asks for
    // a single-frame transmission from a stream.
    let slot = usize::try_from(order).ok()? % FRAME_SLOTS;
    let record = pending.get_mut(slot)?.take()?;
    for byte in record.bytes {
        uart.bwrite_all(&[*byte]).unwrap();
    }
    uart.bflush().unwrap();
    Some((slot, wall_us(release)))
}

pub fn verify_arbitration(uart: &mut Tx<pac::USART2, u8>) {
    let long = [0x61; 16];
    let short = [0x62; 8];
    // With slack, service the shorter frame first. With the tighter
    // deadline, charge a full short frame before permitting reordering.
    for (long_due, expected) in [(4000, [1, 0]), (1850, [0, 1])] {
        let deadlines = [long_due, 4500];
        let mut pending = [
            Some(Record { bytes: &long, due_us: deadlines[0], ticket: 0 }),
            Some(Record { bytes: &short, due_us: deadlines[1], ticket: 1 }),
        ];
        let release = DWT::cycle_count();
        for slot in expected {
            let (chosen, finished) = transmit_next(uart, &mut pending, release, service_us(&short))
                .expect("queued UART record");
            assert_eq!(chosen, slot);
            assert!(finished <= deadlines[slot]);
        }
        assert_eq!(transmit_next(uart, &mut pending, release, 0), None);
    }
}
