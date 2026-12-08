//! Board counters for allocation, stack use and sustained mixed scheduling.

use core::{cell::RefCell, sync::atomic::{AtomicBool, AtomicU32, Ordering::Relaxed}};
use cortex_m::{interrupt::{self, Mutex}, peripheral::DWT, register::msp};
use hepha_kernel as kernel;
use stm32f4xx_hal::{adc::{Adc, Temperature, config::{AdcConfig, Clock, SampleTime}}, pac};
use super::{allocator, mode, CASES, FIELDS, HZ, IMAGE_DUE, UART_DUE};

const PAINT: u32 = 0xa5e7_3c19;
const SENSOR_PERIOD: u32 = 20;
const OUTPUTS: [usize; 6] = [10, 11, 12, 18, 19, 20];

static USE_SCRATCH: AtomicBool = AtomicBool::new(false);
static SCRATCH: [AtomicU32; FIELDS] = [const { AtomicU32::new(0) }; FIELDS];
static ADC: Mutex<RefCell<Option<Adc<pac::ADC1>>>> = Mutex::new(RefCell::new(None));
static SENSOR: [AtomicU32; 5] = [AtomicU32::new(0), AtomicU32::new(u32::MAX),
    AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0)];

#[used]
#[unsafe(no_mangle)]
static HEPHA_PHASE2_RESOURCES: [AtomicU32; 48] = [const { AtomicU32::new(0) }; 48];

unsafe extern "C" {
    static __sdata: u8;
    static __euninit: u8;
    static _stack_end: u8;
    static _stack_start: u8;
}

pub fn scratch() -> Option<&'static [AtomicU32]> {
    USE_SCRATCH.load(Relaxed).then_some(&SCRATCH)
}

pub fn use_scratch() {
    USE_SCRATCH.store(true, Relaxed);
}

#[inline(never)]
pub fn paint_msp() {
    let bottom = (&raw const _stack_end).addr();
    // Reset runs on the MSP with IRQs masked. Paint only the free space
    // below this frame. The unwritten top is conservatively counted as used.
    let current = msp::read() as usize;
    assert!(bottom < current && current <= (&raw const _stack_start).addr());
    for word in (bottom..current).step_by(4) {
        unsafe { (word as *mut u32).write_volatile(PAINT) };
    }
}

pub fn configure_adc(regs: pac::ADC1) {
    let mut adc = Adc::adc1(regs, true, AdcConfig::default().clock(Clock::Pclk2_div_6));
    adc.enable_temperature_and_vref();
    interrupt::free(|cs| ADC.borrow(cs).replace(Some(adc)));
}

pub extern "C" fn sensor() -> ! {
    let mut adc = interrupt::free(|cs| ADC.borrow(cs).borrow_mut().take().unwrap());
    let owner = kernel::current_thread().unwrap();
    loop {
        kernel::sleep(SENSOR_PERIOD);
        let sample = u32::from(adc.convert(&Temperature, SampleTime::Cycles_480));
        let now = DWT::cycle_count();
        let previous = SENSOR[4].swap(now, Relaxed);
        if previous != 0 {
            SENSOR[3].fetch_max(now.wrapping_sub(previous), Relaxed);
        }
        SENSOR[0].fetch_add(1, Relaxed);
        SENSOR[1].fetch_min(sample, Relaxed);
        SENSOR[2].fetch_max(sample, Relaxed);
        kernel::trace::task(kernel::trace::Kind::SensorSample, owner, sample);
    }
}

pub struct Study {
    started: u32,
    expected: [[u32; OUTPUTS.len()]; 3*CASES],
    joint: [u32; 3],
    ai_misses: u32,
    uart_misses: u32,
    suspensions: u32,
    max_wait: u32,
    max_tile: u32,
}

impl Study {
    pub fn new() -> Self {
        Self { started: kernel::uptime_ticks(), expected: [[0; OUTPUTS.len()]; 3*CASES],
               joint: [0; 3], ai_misses: 0, uart_misses: 0, suspensions: 0, max_wait: 0, max_tile: 0 }
    }

    pub fn observe(&mut self, pass: usize, trial: usize, words: &[AtomicU32]) {
        let get = |i: usize| words[i].load(Relaxed);
        let predictions = OUTPUTS.map(get);
        if pass == 0 {
            self.expected[trial] = predictions;
        } else {
            assert_eq!(predictions, self.expected[trial]);
        }
        let release = get(3);
        let ai_misses = [9, 17].into_iter()
            .filter(|&i| get(i).wrapping_sub(release) > IMAGE_DUE).count() as u32;
        let uart_misses = u32::from(get(7).wrapping_sub(get(4)) > UART_DUE);
        self.ai_misses += ai_misses;
        self.uart_misses += uart_misses;
        self.joint[mode(trial)] += u32::from(ai_misses + uart_misses == 0);
        self.suspensions += get(14) + get(22);
        self.max_wait = self.max_wait.max(get(8).wrapping_sub(release)).max(get(16).wrapping_sub(release));
        self.max_tile = self.max_tile.max(get(15)).max(get(23));
    }

    pub fn finish(self, passes: usize) {
        let elapsed = kernel::uptime_ticks().wrapping_sub(self.started);
        let [(count, lo), (hi, gap)] = interrupt::free(|_| [
            (SENSOR[0].load(Relaxed), SENSOR[1].load(Relaxed)),
            (SENSOR[2].load(Relaxed), SENSOR[3].load(Relaxed)),
        ]);
        let (heap, peak, reserve) = allocator::occupancy();
        let app_start = (&raw const __sdata).addr();
        let app_end = (&raw const __euninit).addr();
        let msp_bottom = (&raw const _stack_end).addr();
        let msp_top = (&raw const _stack_start).addr();
        assert!(app_start < app_end && app_end < msp_bottom);
        let msp_first = (msp_bottom..msp_top).step_by(4)
            .find(|&word| unsafe { (word as *const u32).read_volatile() != PAINT }).unwrap_or(msp_top);
        let [switches, switch_cycles, max_switch, idle_cycles, _] = kernel::switch_costs();
        let summary = [
            0x4850_524d, 0x444f_4e45, HZ, passes as u32, (passes*3*CASES) as u32, elapsed,
            count, lo, hi, gap, (app_end-app_start) as u32, heap as u32, peak as u32,
            reserve as u32, (msp_top-msp_bottom) as u32, (msp_top-msp_first) as u32,
            self.joint[0], self.joint[1], self.joint[2], self.ai_misses, self.uart_misses,
            self.suspensions, self.max_wait, self.max_tile, switches, switch_cycles,
            max_switch, idle_cycles, SENSOR_PERIOD, FIELDS as u32, 0, 0,
        ];
        for (cell, value) in HEPHA_PHASE2_RESOURCES.iter().zip(summary) {
            cell.store(value, Relaxed);
        }
        for (i, (reserved, touched)) in kernel::stack_watermarks().into_iter().enumerate() {
            HEPHA_PHASE2_RESOURCES[32+2*i].store(reserved as u32, Relaxed);
            HEPHA_PHASE2_RESOURCES[33+2*i].store(touched as u32, Relaxed);
        }
    }
}
