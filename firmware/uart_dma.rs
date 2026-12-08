//! USART2 TX on DMA1 stream 6, channel 4 (STM32F407 RM0090).

use core::sync::atomic::{AtomicU32, Ordering::{Relaxed, Release}, compiler_fence};
use cortex_m::{asm, interrupt::free, peripheral::{DWT, NVIC}};
use hepha_kernel::Semaphore;
#[cfg(feature = "coordination")]
use hepha_kernel::{coordination, trace};
use stm32f4xx_hal::{pac::{self, interrupt}, serial::Tx};

const RCC_AHB1ENR: usize = 0x4002_3830;
const USART_SR: usize = 0x4000_4400;
const USART_DR: usize = USART_SR + 4;
const USART_CR1: usize = USART_SR + 0x0c;
const USART_CR3: usize = USART_SR + 0x14;
const USART_TC: u32 = 1 << 6;
const USART_TCIE: u32 = 1 << 6;
const USART_DMAT: u32 = 1 << 7;

const DMA_HISR: usize = 0x4002_6004;
const DMA_HIFCR: usize = DMA_HISR + 8;
const STREAM_CR: usize = 0x4002_60a0;
const STREAM_NDTR: usize = STREAM_CR + 4;
const STREAM_PAR: usize = STREAM_CR + 8;
const STREAM_M0AR: usize = STREAM_CR + 12;
const STREAM_FCR: usize = STREAM_CR + 20;
const DMA_TC: u32 = 1 << 21;
const DMA_FLAGS: u32 = 0x003d_0000;
const DMA_ERRORS: u32 = (1 << 16) | (1 << 18) | (1 << 19);
const STREAM_CONFIG: u32 = (4 << 25) | (1 << 10) | (1 << 6) | (1 << 4) | (1 << 2) | (1 << 1);

const MAX_FRAME: usize = 32;
// The default .bss resides in SRAM accessible to DMA. Thread stacks are in CCM.
static mut FRAME: [u8; MAX_FRAME] = [0; MAX_FRAME];
static COMPLETE: Semaphore = Semaphore::new(0, 1);
static DMA_CYCLE: AtomicU32 = AtomicU32::new(0);
static UART_CYCLE: AtomicU32 = AtomicU32::new(0);
static ERROR: AtomicU32 = AtomicU32::new(0);
#[used]
#[unsafe(no_mangle)]
static HEPHA_DMA_FAILURE: [AtomicU32; 9] = [const { AtomicU32::new(0) }; 9];

pub struct TxDma {
    _uart: Tx<pac::USART2, u8>,
    _dma: pac::DMA1,
}

pub struct Transmission {
    pub start: u32,
    pub dma_done: u32,
    pub wire_done: u32,
}

// Only the TxDma owner and the two channel-specific handlers use these registers.
fn read(register: usize) -> u32 {
    unsafe { (register as *const u32).read_volatile() }
}

fn write(register: usize, value: u32) {
    unsafe { (register as *mut u32).write_volatile(value) }
}

impl TxDma {
    pub fn new(uart: Tx<pac::USART2, u8>, dma: pac::DMA1) -> Self {
        write(RCC_AHB1ENR, read(RCC_AHB1ENR) | (1 << 21));
        let _ = read(RCC_AHB1ENR);
        assert_eq!(read(STREAM_CR) & 1, 0);
        write(STREAM_CR, STREAM_CONFIG);
        write(STREAM_FCR, (1 << 7) | (1 << 2)); // FIFO error IRQ, FIFO enabled, quarter full
        write(STREAM_PAR, USART_DR as u32);
        write(DMA_HIFCR, DMA_FLAGS);
        // Called during board initialization, with the peripheral sources disabled.
        unsafe {
            NVIC::unmask(pac::Interrupt::DMA1_STREAM6);
            NVIC::unmask(pac::Interrupt::USART2);
        }
        Self { _uart: uart, _dma: dma }
    }

    pub fn send(&mut self, bytes: &[u8]) -> Transmission {
        assert!(!bytes.is_empty() && bytes.len() <= MAX_FRAME);
        let start = free(|_| {
            assert_eq!(read(STREAM_CR) & 1, 0);
            assert!(!COMPLETE.try_take());
            let buffer = (&raw mut FRAME).cast::<u8>();
            // This driver is the sole writer and the stream is disabled while copying.
            unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), buffer, bytes.len()) };
            compiler_fence(Release);
            asm::dmb();
            DMA_CYCLE.store(0, Relaxed);
            ERROR.store(0, Relaxed);
            write(DMA_HIFCR, DMA_FLAGS);
            write(STREAM_M0AR, buffer as u32);
            write(STREAM_NDTR, bytes.len() as u32);
            write(USART_SR, read(USART_SR) & !USART_TC);
            let start = DWT::cycle_count();
            write(STREAM_CR, STREAM_CONFIG | 1);
            // Fill the FIFO before exposing the pending USART DMA request.
            while read(STREAM_FCR) & (7 << 3) == 4 << 3 {
                assert!(DWT::cycle_count().wrapping_sub(start) < 8400, "DMA FIFO stayed empty");
            }
            #[cfg(feature = "coordination")]
            coordination::start_uart(bytes.len());
            write(USART_CR3, read(USART_CR3) | USART_DMAT);
            start
        });
        let completed = COMPLETE.take_for(10);
        if !completed || ERROR.load(Relaxed) != 0 {
            free(|_| {
                let values = [read(RCC_AHB1ENR), read(STREAM_CR), read(STREAM_NDTR),
                              read(USART_SR), read(USART_CR1), read(USART_CR3), read(DMA_HISR),
                              ERROR.load(Relaxed), DMA_CYCLE.load(Relaxed)];
                for (word, value) in HEPHA_DMA_FAILURE.iter().zip(values) {
                    word.store(value, Relaxed);
                }
                write(USART_CR1, read(USART_CR1) & !USART_TCIE);
                write(USART_CR3, read(USART_CR3) & !USART_DMAT);
                write(STREAM_CR, read(STREAM_CR) & !1);
                write(DMA_HIFCR, DMA_FLAGS);
            });
            panic!("USART2 DMA transfer failed or timed out");
        }
        Transmission {
            start,
            dma_done: DMA_CYCLE.load(Relaxed),
            wire_done: UART_CYCLE.load(Relaxed),
        }
    }
}

#[interrupt]
fn DMA1_STREAM6() {
    #[cfg(feature = "coordination")]
    trace::irq(16 + pac::Interrupt::DMA1_STREAM6 as u32, dma_irq);
    #[cfg(not(feature = "coordination"))]
    dma_irq();
}

fn dma_irq() {
    let status = read(DMA_HISR) & DMA_FLAGS;
    write(DMA_HIFCR, status);
    write(USART_CR3, read(USART_CR3) & !USART_DMAT);
    if status & DMA_ERRORS != 0 || status & DMA_TC == 0 {
        ERROR.store(status | 1, Relaxed);
        assert!(COMPLETE.give());
        return;
    }
    DMA_CYCLE.store(DWT::cycle_count(), Relaxed);
    #[cfg(feature = "coordination")]
    coordination::dma_complete();
    write(USART_CR1, read(USART_CR1) | USART_TCIE);
}

#[interrupt]
fn USART2() {
    #[cfg(feature = "coordination")]
    trace::irq(16 + pac::Interrupt::USART2 as u32, uart_irq);
    #[cfg(not(feature = "coordination"))]
    uart_irq();
}

fn uart_irq() {
    if read(USART_SR) & USART_TC != 0 && read(USART_CR1) & USART_TCIE != 0 {
        UART_CYCLE.store(DWT::cycle_count(), Relaxed);
        #[cfg(feature = "coordination")]
        coordination::finish_uart();
        write(USART_CR1, read(USART_CR1) & !USART_TCIE);
        assert!(COMPLETE.give());
    }
}
