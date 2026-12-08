/* Two native inference workers on the original recorded workload. */
#include <stdint.h>
#include <stddef.h>
#include "model_replay.h"
#include "stm32f407zg_platform.h"

#define REG(a) (*(volatile uint32_t *)(a))
#define TIM(off) REG(0x40000000u + (off))
#define NOW TIM(0x24)
enum { HAR = 1, ASC, UART, CONTROL, FRAMES = 100, TRACE_CAP = 512 };
enum { DISPATCH = 2, RELEASE = 7, FINISHED = 8, IRQ_ENTER = 16, IRQ_EXIT = 17 };
struct window_desc { unsigned due, kind, source_id, offset, hash; };
#include "window_inputs.h"

struct request { uint32_t magic, segment, mode, id; };
struct prediction { uint32_t irq, chosen, start, end, kind, source, hash, ready, scores[5]; };
struct serial { uint32_t start, end, digest; };
struct operator_record { uint32_t id, begin, end; };

#if defined(F4_ZEPHYR)
#define REQUEST_SECTION ".noinit.hepha_request"
#else
#define REQUEST_SECTION ".request"
#endif

volatile struct request HEPHA_SENSOR_REQUEST __attribute__((section(REQUEST_SECTION), used));
volatile struct witness {
    uint32_t magic, done, clock, segment, mode, models, frames, fault, id, end, brr, psc, origin;
    struct prediction jobs[5];
    struct serial serial[FRAMES];
    struct operator_record ops[5][7];
} HEPHA_SENSOR_WITNESS __attribute__((used));

volatile struct trace {
    uint32_t magic, count, overflow, origin;
    uint32_t edge[TRACE_CAP][3];
} HEPHA_COORDINATION_TRACE __attribute__((used));

static unsigned segment, mode, cursor, tx_cursor, focus;
static volatile unsigned pending[3], active[3], op_count[5], running;

static void worker(void *arg);
static void sender(void *arg);
static void control(void *arg);
static void timer_irq(void);
static void edge(unsigned event, unsigned role, unsigned detail);
static void fault(unsigned code) __attribute__((noreturn));

#include "native_port.inc"

static void fault(unsigned code)
{
    __asm volatile("cpsid i" ::: "memory");
    TIM(0x0c) = 0;
    HEPHA_SENSOR_WITNESS.fault = code;
    HEPHA_SENSOR_WITNESS.done = 0x4641494c;
    __asm volatile("dsb; bkpt #0" ::: "memory");
    for (;;) {}
}

static void edge(unsigned event, unsigned role, unsigned detail)
{
    if (!running) return;
    unsigned stamp = NOW;
    if (stamp < focus - 28000 || stamp > focus + 105000) return;
    unsigned mask;
    __asm volatile("mrs %0, primask\ncpsid i" : "=r"(mask) :: "memory");
    unsigned index = HEPHA_COORDINATION_TRACE.count;
    if (index == TRACE_CAP) {
        ++HEPHA_COORDINATION_TRACE.overflow;
    } else {
        /* Timestamp under the mask so a nested IRQ cannot reorder records. */
        stamp = NOW;
        HEPHA_COORDINATION_TRACE.edge[index][0] = (stamp - focus + 28000)*168;
        HEPHA_COORDINATION_TRACE.edge[index][1] = event | (role << 8);
        HEPHA_COORDINATION_TRACE.edge[index][2] = detail;
        ++HEPHA_COORDINATION_TRACE.count;
    }
    __asm volatile("msr primask, %0" :: "r"(mask) : "memory");
}

static void arm_timer(void)
{
    unsigned next = cursor < job_count[segment] ? jobs[segment][cursor].due : UINT32_MAX;
    if (tx_cursor < FRAMES && (tx_cursor+1)*20000 < next) next = (tx_cursor+1)*20000;
    TIM(0x0c) = 0;
    if (next != UINT32_MAX) {
        TIM(0x34) = next;
        TIM(0x10) = ~2u;
        TIM(0x0c) = 2;
        if (NOW >= next) fault(91);
    }
}

static void timer_irq(void)
{
    unsigned at = NOW, due = TIM(0x34);
    native_enter_irq();
    edge(IRQ_ENTER, 255, 44);
    TIM(0x10) = ~2u;
    while (cursor < job_count[segment] && jobs[segment][cursor].due == due) {
        unsigned index = cursor++;
        unsigned kind = jobs[segment][index].kind;
        if (pending[kind] || active[kind]) fault(92);
        pending[kind] = index+1;
        HEPHA_SENSOR_WITNESS.jobs[index].irq = at;
        edge(RELEASE, kind, index+1);
        wake_model(kind);
    }
    if (tx_cursor < FRAMES && (tx_cursor+1)*20000 == due) {
        if (!send_frame(tx_cursor++)) fault(93);
    }
    arm_timer();
    edge(IRQ_EXIT, 255, 44);
    native_leave_irq();
}

void layer_completed(unsigned op, uint32_t begin, uint32_t end)
{
    unsigned kind = current_role();
    if (kind < HAR || kind > ASC || !active[kind]) fault(94);
    unsigned index = active[kind]-1;
    unsigned layer = op_count[index]++;
    if (layer >= 7) fault(95);
    HEPHA_SENSOR_WITNESS.ops[index][layer] = (struct operator_record){op, begin, end};
}

static void worker(void *arg)
{
    unsigned kind = (uintptr_t)arg;
    for (;;) {
        wait_model(kind);
        unsigned selected = pending[kind];
        if (!selected) fault(96);
        unsigned index = selected-1;
        active[kind] = selected;
        pending[kind] = 0;
        volatile struct prediction *out = &HEPHA_SENSOR_WITNESS.jobs[index];
        const struct window_desc *job = &jobs[segment][index];
        out->chosen = NOW;
        out->kind = kind;
        out->source = job->source_id;
        out->ready = kind | (!!pending[HAR]) | (2*!!pending[ASC]);
        struct model_record result = {0};
        replay_window(kind, tensor_bytes+job->offset, &result);
        if (kind == HAR) {
            out->start = result.har_start;
            out->end = result.har_end;
            out->hash = result.har_input_hash;
            for (unsigned i = 0; i < 5; ++i) out->scores[i] = result.har_out_bits[i];
        } else {
            out->start = result.asc_start;
            out->end = result.asc_end;
            out->hash = result.asc_input_hash;
            for (unsigned i = 0; i < 3; ++i) out->scores[i] = result.asc_out[i];
        }
        edge(FINISHED, kind, index+1);
        active[kind] = 0;
    }
}

static void sender(void *arg)
{
    (void)arg;
    for (;;) {
        unsigned sequence = wait_frame();
        uint32_t frame[] = {0x31465053, sequence, (sequence+1)*20000, 2166136261u};
        const uint8_t *bytes = (const uint8_t *)frame;
        for (unsigned i = 0; i < 12; ++i) frame[3] = (frame[3] ^ bytes[i])*16777619u;
        volatile struct serial *out = &HEPHA_SENSOR_WITNESS.serial[sequence];
        out->start = NOW;
        for (unsigned i = 0; i < sizeof frame; ++i) iotosbench_f407_uart_putc((char)bytes[i]);
        while (!(REG(0x40004400)&(1u<<6))) {}
        out->end = NOW;
        out->digest = frame[3];
        HEPHA_SENSOR_WITNESS.frames = sequence+1;
    }
}

static void control(void *arg)
{
    (void)arg;
    timer_enable();
    NOW = 0;
    arm_timer();
    running = 1;
    TIM(0) = 1;
    while (NOW < 2000000 || TIM(0x0c) || active[HAR] || active[ASC]
           || pending[HAR] || pending[ASC] || HEPHA_SENSOR_WITNESS.frames < FRAMES) {
        if (NOW > 2250000) fault(97);
        sleep_ticks(10);
    }
    running = 0;
    HEPHA_SENSOR_WITNESS.models = cursor;
    HEPHA_SENSOR_WITNESS.end = NOW;
    if (cursor != job_count[segment] || HEPHA_COORDINATION_TRACE.overflow) fault(98);
    HEPHA_COORDINATION_TRACE.magic = 0x48545232;
    HEPHA_SENSOR_WITNESS.done = 0x444f4e45;
    __asm volatile("cpsid i; dsb; bkpt #0" ::: "memory");
    for (;;) {}
}

static void workload_start(void)
{
    if (HEPHA_SENSOR_REQUEST.magic != 0x48535251) fault(101);
    segment = HEPHA_SENSOR_REQUEST.segment;
    mode = HEPHA_SENSOR_REQUEST.mode;
    if (segment > 1 || (mode != 20 && mode != 21)) fault(102);
    focus = focus_at[segment];
    REG(0x40023840) |= 1u;
    (void)REG(0x40023840);
    TIM(0) = 0; TIM(0x0c) = 0; TIM(0x28) = 83;
    TIM(0x2c) = UINT32_MAX; TIM(0x14) = 1; TIM(0x10) = 0;
    iotosbench_f407_uart_init();
    if (models_init(BOTH_MODELS)
            || !recorded_quantization_matches(RECORDED_ASC_SCALE, RECORDED_ASC_ZERO)) fault(103);
    HEPHA_SENSOR_WITNESS.magic = 0x48535231;
    HEPHA_SENSOR_WITNESS.clock = 168000000;
    HEPHA_SENSOR_WITNESS.segment = segment;
    HEPHA_SENSOR_WITNESS.mode = mode;
    HEPHA_SENSOR_WITNESS.id = HEPHA_SENSOR_REQUEST.id;
    HEPHA_SENSOR_WITNESS.brr = REG(0x40004408);
    HEPHA_SENSOR_WITNESS.psc = TIM(0x28);
    HEPHA_SENSOR_WITNESS.origin = focus - 28000;
    native_start(mode == 21);
    fault(104);
}

#ifdef F4_ZEPHYR
int main(void)
{
    workload_start();
    return 0;
}
#else
extern uint32_t _stack_top, _bss_begin, _bss_end;
void Reset_Handler(void);
static void default_fault(void) { fault(90); }
typedef void (*vector)(void);
__attribute__((section(".vectors"), used)) static const vector vectors[98] = {
    [0] = (vector)&_stack_top, [1] = Reset_Handler,[2 ... 97] = default_fault,
    [11] = NATIVE_SVC, [14] = NATIVE_PENDSV, [15] = native_tick, [44] = timer_irq
};

__attribute__((used, noinline)) void boot(void)
{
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
