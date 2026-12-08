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

enum { TRIALS = 8 };

typedef struct {
    uint32_t start, end, output[3], core, decision, control, tx, tc, seq;
} Job;

static Job records[TRIALS][3];
static uint32_t releases[TRIALS], received[TRIALS];
static atomic_uint current_trial;
static TaskHandle_t supervisor, controller, transmitter, infer[3];
static QueueHandle_t ready, output;

extern void hepha_replay_model(uint32_t kind, uint32_t index, uint32_t out[3]);

static uint32_t now(void)
{
    return (uint32_t)esp_timer_get_time();
}

static unsigned model_count(unsigned trial)
{
    return 2 + ((trial ^ (trial / 2)) & 1);
}

static void inference(void *arg)
{
    const unsigned model = (uintptr_t)arg;
    for (;;) {
        ulTaskNotifyTake(pdFALSE, portMAX_DELAY);
        unsigned trial = atomic_load_explicit(&current_trial, memory_order_acquire);
        Job *job = &records[trial][model];
        job->core = esp_cpu_get_core_id();
        job->start = now();
        hepha_replay_model(model, trial / 2 + (model == 2), job->output);
        job->end = now();
        BaseType_t status = xQueueSend(ready, &model, 0);
        assert(status == pdPASS);
    }
}

static void control(void *unused)
{
    (void)unused;
    for (;;) {
        ulTaskNotifyTake(pdFALSE, portMAX_DELAY);
        unsigned trial = atomic_load_explicit(&current_trial, memory_order_acquire);
        uint8_t frame[8];
        int result = uart_read_bytes(UART_NUM_0, frame, sizeof frame, pdMS_TO_TICKS(100));
        received[trial] = now();
        unsigned threshold = trial & 1 ? 40 : 24;
        const uint8_t expected[] = {'R', 'X', '0' + trial, '0' + threshold/10,
                                    '0' + threshold%10, '!', '\r', '\n'};
        assert(result == sizeof frame && !memcmp(expected, frame, sizeof frame));
        for (unsigned i = 0; i < model_count(trial); ++i) {
            unsigned model = 0;
            BaseType_t status = xQueueReceive(ready, &model, portMAX_DELAY);
            assert(status == pdPASS && model < 3);
            Job *job = &records[trial][model];
            job->decision = job->output[0] | ((job->output[2] < threshold) << 7);
            job->control = now();
            status = xQueueSend(output, &model, 0);
            assert(status == pdPASS);
        }
    }
}

static void transmit(void *unused)
{
    (void)unused;
    unsigned sequence = 0;
    const uint8_t digits[] = "0123456789abcdef";
    for (;;) {
        unsigned model = 0;
        BaseType_t status = xQueueReceive(output, &model, portMAX_DELAY);
        assert(status == pdPASS && model < 3);
        unsigned trial = atomic_load_explicit(&current_trial, memory_order_acquire);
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
    ESP_ERROR_CHECK(uart_driver_install(UART_NUM_0, 256, 0, 0, NULL, 0));
    ESP_ERROR_CHECK(uart_set_rx_full_threshold(UART_NUM_0, 8));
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
        status = xTaskCreatePinnedToCore(inference, names[model], 4096,
            (void *)(uintptr_t)model, 17 - (model == 2), &infer[model], model == 1);
        assert(status == pdPASS);
    }
    vTaskDelay(3);
    for (unsigned trial = 0; trial < TRIALS; ++trial) {
        atomic_store_explicit(&current_trial, trial, memory_order_release);
        releases[trial] = now();
        printf("HEPHA ESP32 REQUEST %u\n", trial);
        fflush(stdout);
        xTaskNotifyGive(controller);
        for (unsigned j = 0; j < model_count(trial); ++j) {
            xTaskNotifyGive(infer[j]);
        }
        for (unsigned j = 0; j < model_count(trial); ++j) {
            ulTaskNotifyTake(pdFALSE, portMAX_DELAY);
        }
    }
    printf("HEPHA ESP32 FREERTOS-FLOW 240000000 1000 20\n");
    for (unsigned trial = 0; trial < TRIALS; ++trial) {
        printf("HEPHA ESP32 RX %u %" PRIu32 "\n", trial, received[trial]);
        for (unsigned model = 0; model < model_count(trial); ++model) {
            const Job *r = &records[trial][model];
            const uint32_t row[] = {trial, model, releases[trial], r->start, r->end,
                r->output[0], r->output[1], r->output[2], r->core, r->decision,
                r->control, r->tx, r->tc, r->seq};
            printf("HEPHA ESP32 FLOW");
            for (unsigned i = 0; i < sizeof row / sizeof row[0]; ++i) {
                printf(" %" PRIu32, row[i]);
            }
            printf("\n");
        }
    }
    printf("HEPHA ESP32 DONE 20\n");
    fflush(stdout);
}
