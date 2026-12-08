/* Native ESP-IDF FreeRTOS control for the Hepha affinity replay. */
#include <assert.h>
#include <inttypes.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>

#include "driver/uart.h"
#include "esp_cpu.h"
#include "esp_private/esp_clk.h"
#include "esp_timer.h"
#include "freertos/FreeRTOS.h"
#include "freertos/task.h"
#include "hal/uart_ll.h"

enum { ROUNDS = 8, UART_TASK = 0, VISUAL = 1, SOUND_PRO = 2, SOUND_APP = 3 };

typedef struct {
    uint32_t begin, end, core, result[3];
} Model;

typedef struct {
    uint32_t release, dual, tx_start, tx_end;
    Model model[2];
} Record;

static Record records[ROUNDS];
static atomic_uint current;
static TaskHandle_t tasks[4], supervisor;

extern void hepha_replay_model(uint32_t kind, uint32_t index, uint32_t out[3]);

static uint32_t now(void)
{
    return (uint32_t)esp_timer_get_time();
}

static void inference(void *argument)
{
    const uint32_t model = (uintptr_t)argument;
    for (;;) {
        ulTaskNotifyTake(pdFALSE, portMAX_DELAY);
        const unsigned trial = atomic_load_explicit(&current, memory_order_acquire);
        Model *record = &records[trial].model[model];
        record->core = esp_cpu_get_core_id();
        record->begin = now();
        hepha_replay_model(model, trial / 2, record->result);
        record->end = now();
        xTaskNotifyGive(supervisor);
    }
}

static void transmission(void *unused)
{
    (void)unused;
    for (;;) {
        ulTaskNotifyTake(pdFALSE, portMAX_DELAY);
        const unsigned trial = atomic_load_explicit(&current, memory_order_acquire);
        const uint8_t bytes[] = {'S', 'M', '0' + trial, 'T', 'X', '!', '\r', '\n'};
        Record *record = &records[trial];
        record->tx_start = now();
        assert(uart_ll_get_txfifo_len(&UART0) >= sizeof bytes);
        uart_ll_write_txfifo(&UART0, bytes, sizeof bytes);
        while (!uart_ll_is_tx_idle(&UART0)) {
            assert(now() - record->tx_start < 20000);
        }
        record->tx_end = now();
        xTaskNotifyGive(supervisor);
    }
}

void app_main(void)
{
    assert(!esp_cpu_get_core_id() && esp_clk_cpu_freq() == 240000000 && configTICK_RATE_HZ == 1000);
    const uart_config_t settings = {
        .baud_rate = 115200, .data_bits = UART_DATA_8_BITS,
        .parity = UART_PARITY_DISABLE, .stop_bits = UART_STOP_BITS_1,
        .flow_ctrl = UART_HW_FLOWCTRL_DISABLE, .source_clk = UART_SCLK_APB
    };
    ESP_ERROR_CHECK(uart_param_config(UART_NUM_0, &settings));
    supervisor = xTaskGetCurrentTaskHandle();
    vTaskPrioritySet(supervisor, 22);
    const char *names[] = {"uart", "visual", "sound-pro", "sound-app"};
    for (unsigned i = 0; i < 4; ++i) {
        BaseType_t result = xTaskCreatePinnedToCore(i == UART_TASK ? transmission : inference,
            names[i], 4096, (void *)(uintptr_t)(i >= SOUND_PRO), 19 - i, &tasks[i], i == SOUND_APP);
        assert(result == pdPASS);
    }
    vTaskDelay(3);
    for (unsigned trial = 0; trial < ROUNDS; ++trial) {
        Record *record = &records[trial];
        record->dual = (trial ^ (trial / 2)) & 1;
        record->release = now();
        atomic_store_explicit(&current, trial, memory_order_release);
        xTaskNotifyGive(tasks[UART_TASK]);
        xTaskNotifyGive(tasks[VISUAL]);
        xTaskNotifyGive(tasks[SOUND_PRO + record->dual]);
        for (unsigned worker = 0; worker < 3; ++worker) {
            ulTaskNotifyTake(pdFALSE, portMAX_DELAY);
        }
    }
    printf("HEPHA ESP32 FREERTOS 240000000 1000 8\n");
    for (unsigned trial = 0; trial < ROUNDS; ++trial) {
        const Record *r = &records[trial];
        const Model *v = &r->model[0], *a = &r->model[1];
        const uint32_t row[] = {trial, r->release, r->dual, v->begin, v->end,
            v->result[0], v->result[1], v->result[2], a->begin, a->end,
            a->result[0], a->result[1], a->result[2], r->tx_start, r->tx_end, v->core, a->core};
        printf("HEPHA ESP32 PAIR");
        for (unsigned field = 0; field < sizeof row / sizeof row[0]; ++field) {
            printf(" %" PRIu32, row[field]);
        }
        printf("\n");
    }
    printf("HEPHA ESP32 DONE 8\n");
    fflush(stdout);
}
