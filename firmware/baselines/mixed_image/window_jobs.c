/* Native RTOS workers for the paired Cortex-M image, ADC1_REG and UART/DMA workload. */
#include <stdint.h>
#include <stddef.h>
#include "stm32f407zg_platform.h"

#define REG(a) (*(volatile uint32_t *)(a))
#define TIM(off) REG(0x40000000u + (off))
#define USART(off) REG(0x40004400u + (off))
#define CYCLES REG(0xe0001004u)
#define ADC1_REG(off) REG(0x40012000u + (off))
#define DMA1_REG(off) REG(0x40026000u + (off))

#ifndef MATCHED_WINDOWS
#define MATCHED_WINDOWS 18
#endif
enum { HAR = 1, ASC, UART, CONTROL, SENSOR, TRIALS = MATCHED_WINDOWS, FIELDS = 24, TRACE_CAP = 4096 };
enum { DISPATCH = 2, RELEASE = 7, FINISH = 8, BEGIN = 9, END = 10,
       WIRE_START = 13, DMA_DONE = 14, WIRE_DONE = 15, IRQ_IN = 16, IRQ_OUT = 17, ADC_SAMPLE = 24 };
enum { STREAM = 0xa0, FLAGS = 0x3d0000u, STREAM_SETUP = (4u<<25)|(1u<<10)|(1u<<6)|(1u<<4)|(1u<<2)|(1u<<1) };
enum { CLOCK = 168000000, ADC_PERIOD = 20 };

#ifdef F4_MATCHED_MEMORY
#define MEMORY_WORDS 12
#else
#define MEMORY_WORDS 0
#endif
volatile uint32_t HEPHA_PHASE3_NATIVE[12+TRIALS*FIELDS+MEMORY_WORDS] __attribute__((used));
volatile struct trace {
    uint32_t magic, count, lost, origin;
    uint32_t entries[TRACE_CAP][3];
} HEPHA_COORDINATION_TRACE __attribute__((used));

static volatile unsigned trial, release_pending, running, adc_samples, adc_max_gap;
static uint8_t dma_buffer[16] __attribute__((aligned(4)));
static const uint32_t offsets[] = {5000, 20000, 35000};

static void worker(void *arg);
static void sender(void *arg);
static void control(void *arg);
static void sensor(void *arg);
static void timer_irq(void);
static void dma_irq(void);
static void usart_irq(void);
static void edge(unsigned event, unsigned role, unsigned detail);
static void fault(unsigned code) __attribute__((noreturn));

static unsigned input_case(unsigned window) { return (window % 18)/3; }

extern void hepha_image_begin(unsigned slot, unsigned generation, unsigned sample, unsigned gated);
extern unsigned hepha_image_step(unsigned slot, unsigned generation, uint32_t output[3]);

#include "native_port.inc"

static volatile uint32_t *row(unsigned window)
{
    return HEPHA_PHASE3_NATIVE + 12 + window*FIELDS;
}

static void fault(unsigned code)
{
    __asm volatile("cpsid i" ::: "memory");
    TIM(0x0c) = 0;
    HEPHA_PHASE3_NATIVE[0] = 0x4641494cu;
    HEPHA_PHASE3_NATIVE[1] = code;
    __asm volatile("dsb; bkpt #0" ::: "memory");
    for (;;) {}
}

void hepha_native_failure(uint32_t code) { fault(code); }

static void edge(unsigned event, unsigned role, unsigned detail)
{
    if (!running || ((event == BEGIN || event == END) && trial >= 3)) return;
    unsigned saved;
    __asm volatile("mrs %0, primask\ncpsid i" : "=r"(saved) :: "memory");
    volatile struct trace *t = &HEPHA_COORDINATION_TRACE;
    unsigned i = t->count;
    if (i < TRACE_CAP) {
        t->entries[i][0] = CYCLES - t->origin;
        t->entries[i][1] = event | (role<<8);
        t->entries[i][2] = detail;
        t->count = i+1;
    } else {
        ++t->lost;
    }
    __asm volatile("msr primask, %0" :: "r"(saved) : "memory");
}

static void timer_irq(void)
{
    native_enter_irq();
    edge(IRQ_IN, 255, 44);
    TIM(0x10) = ~2u;
    volatile uint32_t *w = row(trial);
    if (release_pending) {
        release_pending = 0;
        w[3] = CYCLES;
        TIM(0x34) += offsets[input_case(trial)%3];
        edge(RELEASE, HAR, trial*3+1);
        edge(RELEASE, ASC, trial*3+2);
        wake_model(HAR);
        wake_model(ASC);
    } else {
        TIM(0x0c) = 0;
        w[4] = CYCLES;
        edge(RELEASE, UART, trial*3+3);
        if (!send_frame(trial)) fault(91);
    }
    edge(IRQ_OUT, 255, 44);
    native_leave_irq();
}

static void dma_irq(void)
{
    native_enter_irq();
    edge(IRQ_IN, 255, 33);
    uint32_t flags = DMA1_REG(4) & FLAGS;
    DMA1_REG(12) = flags;
    USART(0x14) &= ~(1u<<7);
    if ((flags & ((1u<<21)|(1u<<19)|(1u<<18)|(1u<<16))) != (1u<<21)) fault(92);
    row(trial)[6] = CYCLES;
    edge(DMA_DONE, UART, trial);
    USART(0x0c) |= 1u<<6;
    edge(IRQ_OUT, 255, 33);
    native_leave_irq();
}

static void usart_irq(void)
{
    native_enter_irq();
    edge(IRQ_IN, 255, 54);
    if ((USART(0) & USART(0x0c) & (1u<<6)) == 0) fault(93);
    USART(0x0c) &= ~(1u<<6);
    row(trial)[7] = CYCLES;
    edge(WIRE_DONE, UART, trial);
    wake_model(UART);
    edge(IRQ_OUT, 255, 54);
    native_leave_irq();
}

static void worker(void *arg)
{
    unsigned role = (uintptr_t)arg;
    unsigned slot = role - HAR;
    for (;;) {
        wait_model(role);
        unsigned window = trial;
        unsigned input = input_case(window);
        unsigned generation = window+1;
        volatile uint32_t *job = row(window)+8+8*slot;
        job[0] = CYCLES;
        hepha_image_begin(slot, generation, input+slot, slot == 0 && (TRIALS == 18 || input != 5));
        unsigned output[3], units, step = 0, longest = 0;
        do {
            edge(BEGIN, role, step);
            unsigned started = CYCLES;
            units = hepha_image_step(slot, generation, output);
            unsigned elapsed = CYCLES - started;
            if (elapsed > longest) longest = elapsed;
            edge(END, role, step++);
        } while (units == 0);
        if (step != units) fault(94);
        job[1] = CYCLES;
        for (unsigned i = 0; i < 3; ++i) job[2+i] = output[i];
        job[5] = units;
        job[7] = longest;
        edge(FINISH, role, window);
        signal_control();
    }
}

static void sender(void *arg)
{
    (void)arg;
    for (;;) {
        unsigned window = wait_frame();
        uint32_t header[] = {0x31465053u, window, offsets[input_case(window)%3]/1000};
        uint32_t digest = 2166136261u;
        const uint8_t *bytes = (const uint8_t *)header;
        for (unsigned i = 0; i < 12; ++i) {
            dma_buffer[i] = bytes[i];
            digest = (digest ^ bytes[i])*16777619u;
        }
        for (unsigned i = 0; i < 4; ++i) dma_buffer[12+i] = (uint8_t)(digest>>(i*8));
        if (DMA1_REG(STREAM) & 1u) fault(95);
        __asm volatile("dmb" ::: "memory");
        DMA1_REG(12) = FLAGS;
        DMA1_REG(STREAM+4) = sizeof dma_buffer;
        DMA1_REG(STREAM+12) = (uintptr_t)dma_buffer;
        USART(0) &= ~(1u<<6);
        row(window)[5] = CYCLES;
        edge(WIRE_START, UART, window);
        DMA1_REG(STREAM) = STREAM_SETUP|1;
        while ((DMA1_REG(STREAM+20)&(7u<<3)) == (4u<<3)) {
            if (CYCLES - row(window)[5] > 8400u) fault(96);
        }
        USART(0x14) |= 1u<<7;
        wait_model(UART);
        signal_control();
    }
}

static void sensor(void *arg)
{
    (void)arg;
    unsigned last = 0;
    for (;;) {
        sleep_ticks(ADC_PERIOD);
        ADC1_REG(0x08) |= 1u<<30;
        while (!(ADC1_REG(0) & (1u<<1))) {}
        unsigned value = ADC1_REG(0x4c);
        unsigned now = CYCLES;
        if (last && now-last > adc_max_gap) adc_max_gap = now-last;
        last = now;
        ++adc_samples;
        edge(ADC_SAMPLE, SENSOR, value);
    }
}

static void control(void *arg)
{
    (void)arg;
    timer_enable();
    HEPHA_COORDINATION_TRACE.origin = CYCLES;
    running = 1;
    for (unsigned w = 0; w < TRIALS; ++w) {
        trial = w;
        row(w)[0] = input_case(w);
        row(w)[1] = 1;
        row(w)[2] = offsets[input_case(w)%3]/1000;
        release_pending = 1;
        TIM(0x34) = TIM(0x24) + 100;
        TIM(0x10) = ~2u;
        TIM(0x0c) = 2;
        for (unsigned i = 0; i < 3; ++i) wait_model(CONTROL);
    }
    running = 0;
    HEPHA_COORDINATION_TRACE.magic = 0x48545232u;
    HEPHA_PHASE3_NATIVE[0] = 0x48504e33u;
    HEPHA_PHASE3_NATIVE[2] = CLOCK;
    HEPHA_PHASE3_NATIVE[3] = TRIALS;
    HEPHA_PHASE3_NATIVE[4] = FIELDS;
    HEPHA_PHASE3_NATIVE[5] = adc_samples;
    HEPHA_PHASE3_NATIVE[6] = adc_max_gap;
    HEPHA_PHASE3_NATIVE[7] = USART(8);
    HEPHA_PHASE3_NATIVE[8] = HEPHA_COORDINATION_TRACE.lost;
#ifdef F4_MATCHED_MEMORY
    native_memory(HEPHA_PHASE3_NATIVE+12+TRIALS*FIELDS);
#endif
    HEPHA_PHASE3_NATIVE[1] = 0x444f4e45u;
    __asm volatile("cpsid i; dsb; bkpt #0" ::: "memory");
    for (;;) {}
}

static void workload_start(void)
{
    REG(0xe000edfc) |= 1u<<24;
    REG(0xe0001000) |= 1;
    CYCLES = 0;
    REG(0x40023840) |= 1;
    TIM(0) = 0; TIM(0x0c) = 0; TIM(0x28) = 83;
    TIM(0x2c) = UINT32_MAX; TIM(0x14) = 1; TIM(0x10) = 0; TIM(0) = 1;
    iotosbench_f407_uart_init();
    REG(0x40023830) |= 1u<<21;
    (void)REG(0x40023830);
    DMA1_REG(STREAM) = STREAM_SETUP;
    DMA1_REG(STREAM+20) = (1u<<7)|(1u<<2);
    DMA1_REG(STREAM+8) = 0x40004404u;
    REG(0x40023844) |= 1u<<8;
    (void)REG(0x40023844);
    REG(0x40012304u) = (2u<<16)|(1u<<23);
    ADC1_REG(0x0c) = 7u<<18;
    ADC1_REG(0x2c) = 0;
    ADC1_REG(0x34) = 16;
    ADC1_REG(0x08) = 1;
    native_start(1);
    fault(98);
}

#ifdef F4_ZEPHYR
int main(void)
{
    workload_start();
    return 0;
}
#else
extern uint32_t _stack_top, _bss_begin, _bss_end, _data_load, _data_begin, _data_end;
void Reset_Handler(void);
static void default_fault(void) { fault(90); }
typedef void (*vector)(void);
__attribute__((section(".vectors"), used)) static const vector vectors[98] = {
    [0] = (vector)&_stack_top, [1] = Reset_Handler, [2 ... 97] = default_fault,
    [11] = NATIVE_SVC, [14] = NATIVE_PENDSV, [15] = native_tick,
    [33] = dma_irq, [44] = timer_irq, [54] = usart_irq
};

__attribute__((used, noinline)) void boot(void)
{
    const uint32_t *initial = &_data_load;
    for (volatile uint32_t *p = &_data_begin; p < &_data_end; ++p) *p = *initial++;
    for (volatile uint32_t *p = &_bss_begin; p < &_bss_end; ++p) *p = 0;
    REG(0xe000ed08) = (uintptr_t)vectors;
    REG(0xe000ed88) |= 15u<<20;
    __asm volatile("dsb; isb" ::: "memory");
    iotosbench_f407_clock_init();
    workload_start();
}

__attribute__((naked)) void Reset_Handler(void)
{
    __asm volatile("cpsid i\nldr r0, =_stack_top\nmsr msp, r0\nb boot");
}
#endif
