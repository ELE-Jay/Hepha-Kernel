/* FreeRTOS control for the same fixed AI, policy command and reporting pipeline. */
#include <assert.h>
#include <inttypes.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>

#include "driver/uart.h"
#include "esp_cpu.h"
#include "esp_private/esp_clk.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/queue.h"
#include "freertos/task.h"
#include "hal/uart_ll.h"
#ifdef HEPHA_PHASE3_BATCH
#include "esp_heap_caps.h"
static atomic_uint epoch;
static unsigned sequence;
#endif
#ifdef HEPHA_PHASE3_HANDOFF
static TaskHandle_t continuation_worker;
static atomic_uint sent_at[7], taken_at[7];
#endif

#ifdef HEPHA_PHASE2_BASELINE
#include "esp_intr_alloc.h"
#include "soc/uart_reg.h"
enum { TRIALS = 7 };
#else
enum { TRIALS = 8 };
#endif

typedef struct {
    uint32_t start, end, output[3], core, decision, control, tx, tc, seq;
} Job;

static Job records[TRIALS][3];
static uint32_t releases[TRIALS];
static atomic_uint received[TRIALS];
static atomic_uint current_trial;
static TaskHandle_t supervisor, controller, transmitter, infer[3];
static QueueHandle_t ready, output;

extern void hepha_replay_model(uint32_t kind, uint32_t index, uint32_t out[3]);
#ifdef HEPHA_PHASE2_BASELINE
extern void hepha_matched_begin(uint32_t model, uint32_t generation, uint32_t sample, uint32_t gated);
extern uint32_t hepha_matched_step(uint32_t model, uint32_t generation, uint32_t out[3]);
extern void hepha_matched_resume(uint32_t model, uint32_t generation);
#endif

static uint32_t now(void)
{
    return (uint32_t)esp_timer_get_time();
}

static unsigned first_case(void)
{
#ifdef HEPHA_PHASE3_W7
    return 6;
#else
    return 0;
#endif
}

static unsigned model_count(unsigned trial)
{
#ifdef HEPHA_PHASE2_BASELINE
    const unsigned counts[] = {1, 1, 2, 2, 3, 2, 3};
    return counts[trial];
#else
    return 2 + ((trial ^ (trial / 2)) & 1);
#endif
}

#ifdef HEPHA_PHASE2_BASELINE
static void rx_irq(void *unused)
{
    (void)unused;
    uart_ll_disable_intr_mask(&UART0, UART_RXFIFO_FULL_INT_ENA_M);
    uart_ll_clr_intsts_mask(&UART0, UART_RXFIFO_FULL_INT_CLR_M);
    unsigned trial = atomic_load_explicit(&current_trial, memory_order_acquire);
    atomic_store_explicit(&received[trial], now(), memory_order_release);
    BaseType_t wake = pdFALSE;
    vTaskNotifyGiveFromISR(controller, &wake);
    if (wake) portYIELD_FROM_ISR();
}

static void read_frame(uint8_t frame[8])
{
    uint32_t start = now();
    while (uart_ll_get_rxfifo_len(&UART0) < 8) {
        assert(now() - start < 20000);
    }
    uart_ll_read_rxfifo(&UART0, frame, 8);
}
#endif

static void inference(void *arg)
{
    const unsigned model = (uintptr_t)arg;
    for (;;) {
        ulTaskNotifyTake(pdFALSE, portMAX_DELAY);
        unsigned trial = atomic_load_explicit(&current_trial, memory_order_acquire);
        Job *job = &records[trial][model];
        job->core = esp_cpu_get_core_id();
        job->start = now();
#ifdef HEPHA_PHASE2_BASELINE
        unsigned gated = model == 0 || (model == 1 && trial != 6);
        unsigned generation = trial+1, sample = trial;
#ifdef HEPHA_PHASE3_BATCH
        unsigned batch = atomic_load_explicit(&epoch, memory_order_acquire);
        generation += batch*TRIALS;
        sample = (trial + batch*7) % 23;
#endif
        hepha_matched_begin(model, generation, sample, gated);
        while (!hepha_matched_step(model, generation, job->output)) {
#ifdef HEPHA_PHASE3_HANDOFF
            if (model == 2) {
                assert(esp_cpu_get_core_id() == 0);
                atomic_store(&sent_at[trial], now());
                xTaskNotifyGive(continuation_worker);
                break;
            }
#endif
            hepha_matched_resume(model, generation);
        }
#ifdef HEPHA_PHASE3_HANDOFF
        if (model == 2) continue;
#endif
#else
        hepha_replay_model(model, trial / 2 + (model == 2), job->output);
#endif
        job->end = now();
        BaseType_t status = xQueueSend(ready, &model, 0);
        assert(status == pdPASS);
    }
}

#ifdef HEPHA_PHASE3_HANDOFF
static void continued(void *unused)
{
    (void)unused;
    for (;;) {
        ulTaskNotifyTake(pdFALSE, portMAX_DELAY);
        unsigned trial = atomic_load_explicit(&current_trial, memory_order_acquire);
        unsigned generation = atomic_load_explicit(&epoch, memory_order_acquire)*TRIALS+trial+1;
        unsigned model = 2;
        Job *job = &records[trial][model];
        hepha_matched_resume(model, generation);
        atomic_store(&taken_at[trial], now());
        assert(esp_cpu_get_core_id() == 1);
        assert(hepha_matched_step(model, generation, job->output) == 2);
        job->core = esp_cpu_get_core_id();
        job->end = now();
        assert(xQueueSend(ready, &model, 0) == pdPASS);
    }
}
#endif

static void send_report(unsigned trial, unsigned model);

static void control(void *unused)
{
    (void)unused;
    for (;;) {
        ulTaskNotifyTake(pdFALSE, portMAX_DELAY);
        unsigned trial = atomic_load_explicit(&current_trial, memory_order_acquire);
        unsigned threshold = trial & 1 ? 40 : 24;
        unsigned commands = 1;
#ifdef HEPHA_PHASE2_BASELINE
        if (trial == 5) commands = 3;
#endif
        for (unsigned i = 0; i < commands; ++i) {
            uint8_t frame[8];
#ifdef HEPHA_PHASE2_BASELINE
            read_frame(frame);
#else
            int result = uart_read_bytes(UART_NUM_0, frame, sizeof frame, pdMS_TO_TICKS(100));
            received[trial] = now();
            assert(result == sizeof frame);
#endif
            const uint8_t expected[] = {'R', 'X', '0' + trial, '0' + threshold/10,
                                        '0' + threshold%10, '!', '\r', '\n'};
            assert(!memcmp(expected, frame, sizeof frame));
            if (i+1 < commands) threshold += 2;
        }
        for (unsigned i = 0; i < model_count(trial); ++i) {
            unsigned model = 0;
            BaseType_t status = xQueueReceive(ready, &model, portMAX_DELAY);
            assert(status == pdPASS && model < 3);
            Job *job = &records[trial][model];
            job->decision = job->output[0] | ((job->output[2] < threshold) << 7);
            job->control = now();
#ifdef HEPHA_PHASE2_BASELINE
            if (trial == 0 || trial == 2) {
                send_report(trial, model);
                continue;
            }
#endif
            status = xQueueSend(output, &model, 0);
            assert(status == pdPASS);
        }
    }
}

static void send_report(unsigned trial, unsigned model)
{
#ifndef HEPHA_PHASE3_BATCH
    static unsigned sequence = 0;
#endif
    const uint8_t digits[] = "0123456789abcdef";
    Job *job = &records[trial][model];
    uint32_t decision = job->decision;
    const uint8_t frame[] = {'P', '0'+trial, '0'+model, digits[decision >> 4],
                             digits[decision & 15], '!', '\r', '\n'};
    job->tx = now();
    assert(uart_ll_get_txfifo_len(&UART0) >= sizeof frame);
    uart_ll_write_txfifo(&UART0, frame, sizeof frame);
    while (!uart_ll_is_tx_idle(&UART0)) {
        assert(now() - job->tx < 20000);
    }
    job->tc = now();
    job->seq = ++sequence;
    xTaskNotifyGive(supervisor);
}

static void transmit(void *unused)
{
    (void)unused;
    for (;;) {
        unsigned model = 0;
        BaseType_t status = xQueueReceive(output, &model, portMAX_DELAY);
        assert(status == pdPASS && model < 3);
        send_report(atomic_load_explicit(&current_trial, memory_order_acquire), model);
    }
}

static void episode(void)
{
    for (unsigned trial = first_case(); trial < TRIALS; ++trial) {
        atomic_store_explicit(&current_trial, trial, memory_order_release);
        releases[trial] = now();
#ifdef HEPHA_PHASE2_BASELINE
        uart_ll_clr_intsts_mask(&UART0, UART_RXFIFO_FULL_INT_CLR_M);
        uart_ll_ena_intr_mask(&UART0, UART_RXFIFO_FULL_INT_ENA_M);
#endif
        printf("HEPHA ESP32 REQUEST %u\n", trial);
        fflush(stdout);
#ifndef HEPHA_PHASE2_BASELINE
        xTaskNotifyGive(controller);
#endif
        for (unsigned j = 0; j < model_count(trial); ++j) {
#ifdef HEPHA_PHASE2_BASELINE
            if (trial == 6 && j == 2) vTaskDelay(12);
#endif
            xTaskNotifyGive(infer[j]);
        }
        for (unsigned j = 0; j < model_count(trial); ++j) {
            ulTaskNotifyTake(pdFALSE, portMAX_DELAY);
        }
    }
}

static void report(void)
{
    unsigned total = 0;
    for (unsigned trial = first_case(); trial < TRIALS; ++trial) total += model_count(trial);
#ifdef HEPHA_PHASE3_BATCH
    printf("HEPHA ESP32 FREERTOS-PHASE3 240000000 1000 %u\n", total);
#elif defined(HEPHA_PHASE2_BASELINE)
    printf("HEPHA ESP32 FREERTOS-PHASE2 240000000 1000 %u\n", total);
#else
    printf("HEPHA ESP32 FREERTOS-FLOW 240000000 1000 %u\n", total);
#endif
    for (unsigned trial = first_case(); trial < TRIALS; ++trial) {
        printf("HEPHA ESP32 RX %u %" PRIu32 "\n", trial,
               (uint32_t)atomic_load_explicit(&received[trial], memory_order_acquire));
#ifdef HEPHA_PHASE3_HANDOFF
        if (model_count(trial) == 3) {
            printf("HEPHA ESP32 NATIVE-MOVE %u %u %u\n", trial, (unsigned)atomic_load(&sent_at[trial]),
                   (unsigned)atomic_load(&taken_at[trial]));
        }
#endif
        for (unsigned model = 0; model < model_count(trial); ++model) {
            const Job *r = &records[trial][model];
            const uint32_t row[] = {trial, model, releases[trial], r->start, r->end,
                r->output[0], r->output[1], r->output[2], r->core, r->decision,
                r->control, r->tx, r->tc, r->seq};
            printf("HEPHA ESP32 FLOW");
            for (unsigned i = 0; i < sizeof row / sizeof row[0]; ++i) {
                printf(" %u", (unsigned)row[i]);
            }
            printf("\n");
        }
    }
    printf("HEPHA ESP32 DONE %u\n", total);
    fflush(stdout);
}

void app_main(void)
{
    assert(!esp_cpu_get_core_id() && esp_clk_cpu_freq() == 240000000 && configTICK_RATE_HZ == 1000);
    const uart_config_t settings = {
        .baud_rate = 115200, .data_bits = UART_DATA_8_BITS, .parity = UART_PARITY_DISABLE,
        .stop_bits = UART_STOP_BITS_1, .flow_ctrl = UART_HW_FLOWCTRL_DISABLE,
        .source_clk = UART_SCLK_APB
    };
    ESP_ERROR_CHECK(uart_param_config(UART_NUM_0, &settings));
#ifdef HEPHA_PHASE2_BASELINE
    uart_ll_disable_intr_mask(&UART0, UINT32_MAX);
    uart_ll_set_rxfifo_full_thr(&UART0, 8);
    ESP_ERROR_CHECK(esp_intr_alloc(ETS_UART0_INTR_SOURCE, ESP_INTR_FLAG_LEVEL1, rx_irq, NULL, NULL));
#else
    ESP_ERROR_CHECK(uart_driver_install(UART_NUM_0, 256, 0, 0, NULL, 0));
    ESP_ERROR_CHECK(uart_set_rx_full_threshold(UART_NUM_0, 8));
#endif
    ready = xQueueCreate(4, sizeof(unsigned));
    output = xQueueCreate(4, sizeof(unsigned));
    assert(ready && output);
    supervisor = xTaskGetCurrentTaskHandle();
    vTaskPrioritySet(supervisor, 22);
    BaseType_t status = xTaskCreatePinnedToCore(control, "control", 4096, NULL, 20, &controller, 0);
    assert(status == pdPASS);
    status = xTaskCreatePinnedToCore(transmit, "uart-tx", 4096, NULL, 19, &transmitter, 0);
    assert(status == pdPASS);
    const char *names[] = {"camera-a", "audio", "camera-b"};
    for (unsigned model = 0; model < 3; ++model) {
        unsigned core = model == 1;
#if defined(HEPHA_PHASE3_BATCH) && !defined(HEPHA_PHASE3_HANDOFF)
        if (model == 2) core = 1;
#endif
        status = xTaskCreatePinnedToCore(inference, names[model], 4096,
            (void *)(uintptr_t)model, 17 - (model == 2), &infer[model], core);
        assert(status == pdPASS);
    }
#ifdef HEPHA_PHASE3_HANDOFF
    assert(xTaskCreatePinnedToCore(continued, "camera-resume", 4096, NULL, 16,
                                   &continuation_worker, 1) == pdPASS);
#endif
    vTaskDelay(3);
#ifdef HEPHA_PHASE3_BATCH
    uint32_t opened = now();
    for (unsigned i = 0; i < 100; ++i) {
        sequence = 0;
        atomic_store_explicit(&epoch, i, memory_order_release);
        printf("HEPHA ESP32 EPISODE %u\n", i);
        episode();
        report();
    }
    const unsigned cap = MALLOC_CAP_INTERNAL | MALLOC_CAP_8BIT;
    printf("HEPHA ESP32 HEAP %u %u %u\n", (unsigned)heap_caps_get_total_size(cap),
           (unsigned)heap_caps_get_free_size(cap), (unsigned)heap_caps_get_minimum_free_size(cap));
    printf("HEPHA ESP32 STACK 0 1 4096 %u\n", 4096u-(unsigned)uxTaskGetStackHighWaterMark(controller));
    printf("HEPHA ESP32 STACK 0 2 4096 %u\n", 4096u-(unsigned)uxTaskGetStackHighWaterMark(transmitter));
    for (unsigned i = 0; i < 3; ++i) {
        printf("HEPHA ESP32 STACK %u %u 4096 %u\n",
#ifdef HEPHA_PHASE3_HANDOFF
            (unsigned)(i == 1), i+3,
#else
            (unsigned)(i != 0), i+3,
#endif
            4096u-(unsigned)uxTaskGetStackHighWaterMark(infer[i]));
    }
#ifdef HEPHA_PHASE3_HANDOFF
    printf("HEPHA ESP32 STACK 1 6 4096 %u\n", 4096u-(unsigned)uxTaskGetStackHighWaterMark(continuation_worker));
#endif
    printf("HEPHA ESP32 BATCH-DONE 100 %u\n", (unsigned)(now()-opened));
    fflush(stdout);
#else
    episode();
    report();
#endif
}
