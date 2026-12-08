/* The four tasks use the scheduler and wait primitives of the selected kernel. */

#ifdef F4_MATCHED_IMAGE
#define NATIVE_LAST SENSOR
#define MODEL_STACK 5376
#define UART_STACK 2048
#define CONTROL_STACK 3072
#else
#define NATIVE_LAST CONTROL
#define MODEL_STACK 2304
#define UART_STACK 1024
#define CONTROL_STACK 1024
#endif

#ifdef F4_ZEPHYR
#include <zephyr/kernel.h>
#include <zephyr/irq.h>

#undef errno
static int replay_errno;
int *__errno(void) { return &replay_errno; }

K_SEM_DEFINE(har_ready, 0, 1);
K_SEM_DEFINE(asc_ready, 0, 1);
#ifdef F4_MATCHED_IMAGE
K_SEM_DEFINE(uart_done, 0, 2);
K_SEM_DEFINE(control_done, 0, 3);
K_THREAD_STACK_DEFINE(sensor_stack, 1024);
#endif
K_MSGQ_DEFINE(packets, sizeof(unsigned), 8, 4);
K_THREAD_STACK_DEFINE(har_stack, MODEL_STACK);
K_THREAD_STACK_DEFINE(asc_stack, MODEL_STACK);
K_THREAD_STACK_DEFINE(uart_stack, UART_STACK);
K_THREAD_STACK_DEFINE(control_stack, CONTROL_STACK);
static struct k_thread threads[NATIVE_LAST+1];

static unsigned role(const void *task)
{
    for (unsigned i = HAR; i <= NATIVE_LAST; ++i) if (task == &threads[i]) return i;
    return 7;
}

static unsigned current_role(void) { return role(k_current_get()); }
void sys_trace_thread_switched_in_user(void) { edge(DISPATCH, current_role(), 0); }
static void native_enter_irq(void) {}
static void native_leave_irq(void) {}
static void sleep_ticks(unsigned ticks) { k_sleep(K_TICKS(ticks)); }
static struct k_sem *notification(unsigned kind)
{
#ifdef F4_MATCHED_IMAGE
    if (kind == UART) return &uart_done;
    if (kind == CONTROL) return &control_done;
#endif
    return kind == HAR ? &har_ready : &asc_ready;
}
static void wake_model(unsigned kind) { k_sem_give(notification(kind)); }
static void wait_model(unsigned kind) { k_sem_take(notification(kind), K_FOREVER); }
static int send_frame(unsigned seq) { return k_msgq_put(&packets, &seq, K_NO_WAIT) == 0; }
static unsigned wait_frame(void)
{
    unsigned seq;
    if (k_msgq_get(&packets, &seq, K_FOREVER)) fault(105);
    return seq;
}

static void zephyr_irq(const void *unused) { (void)unused; timer_irq(); }
#ifdef F4_MATCHED_IMAGE
static void zephyr_dma(const void *unused) { (void)unused; dma_irq(); }
static void zephyr_usart(const void *unused) { (void)unused; usart_irq(); }
static void signal_control(void) { k_sem_give(&control_done); }
#endif
static void timer_enable(void)
{
    IRQ_CONNECT(28, 6, zephyr_irq, NULL, 0);
    irq_enable(28);
#ifdef F4_MATCHED_IMAGE
    IRQ_CONNECT(17, 6, zephyr_dma, NULL, 0);
    IRQ_CONNECT(38, 6, zephyr_usart, NULL, 0);
    irq_enable(17);
    irq_enable(38);
#endif
}

#ifdef F4_MATCHED_MEMORY
static void native_memory(volatile uint32_t *out)
{
    out[0] = out[1] = 0;
    for (unsigned role = HAR; role <= NATIVE_LAST; ++role) {
        size_t unused;
        if (k_thread_stack_space_get(&threads[role], &unused) != 0) fault(111);
        size_t reserve = threads[role].stack_info.size;
        out[2+(role-HAR)*2] = reserve;
        out[3+(role-HAR)*2] = reserve - unused;
    }
}
#endif

static void zephyr_worker(void *arg, void *unused1, void *unused2)
{
    (void)unused1; (void)unused2;
    unsigned kind = (uintptr_t)arg;
    if (kind == CONTROL) control(NULL);
    else if (kind == UART) sender(NULL);
#ifdef F4_MATCHED_IMAGE
    else if (kind == SENSOR) sensor(NULL);
#endif
    else worker(arg);
}

static void native_start(unsigned har_first)
{
    k_thread_create(&threads[HAR], har_stack, K_THREAD_STACK_SIZEOF(har_stack),
                    zephyr_worker, (void *)HAR, NULL, NULL, har_first ? 2 : 3, 0, K_NO_WAIT);
    k_thread_create(&threads[ASC], asc_stack, K_THREAD_STACK_SIZEOF(asc_stack),
                    zephyr_worker, (void *)ASC, NULL, NULL, har_first ? 3 : 2, 0, K_NO_WAIT);
    k_thread_create(&threads[UART], uart_stack, K_THREAD_STACK_SIZEOF(uart_stack),
                    zephyr_worker, (void *)UART, NULL, NULL, 1, 0, K_NO_WAIT);
    k_thread_create(&threads[CONTROL], control_stack, K_THREAD_STACK_SIZEOF(control_stack),
                    zephyr_worker, (void *)CONTROL, NULL, NULL,
                    4, 0, K_NO_WAIT);
#ifdef F4_MATCHED_IMAGE
    k_thread_create(&threads[SENSOR], sensor_stack, K_THREAD_STACK_SIZEOF(sensor_stack),
                    zephyr_worker, (void *)SENSOR, NULL, NULL, 0, 0, K_NO_WAIT);
#endif
    k_sleep(K_FOREVER);
}

#elif defined(F4_RTTHREAD)
#include "rtthread.h"
#include "rthw.h"

#define NATIVE_SVC default_fault
#define NATIVE_PENDSV PendSV_Handler
void PendSV_Handler(void);
static struct rt_thread threads[NATIVE_LAST+1];
static struct rt_semaphore ready[NATIVE_LAST+1];
static struct rt_messagequeue packets;
static _Alignas(8) uint8_t har_stack[MODEL_STACK], asc_stack[MODEL_STACK],
    uart_stack[UART_STACK], control_stack[CONTROL_STACK];
#ifdef F4_MATCHED_IMAGE
static _Alignas(8) uint8_t sensor_stack[1024];
#endif
static _Alignas(RT_ALIGN_SIZE) uint8_t queue_storage[RT_MQ_BUF_SIZE(sizeof(unsigned), 8)];

static unsigned role(const void *task)
{
    for (unsigned i = HAR; i <= NATIVE_LAST; ++i) if (task == &threads[i]) return i;
    return 7;
}

static unsigned current_role(void) { return role(rt_thread_self()); }
void sample_rtthread_switch(void) { edge(DISPATCH, current_role(), 0); }
static void native_enter_irq(void) { rt_interrupt_enter(); }
static void native_leave_irq(void) { rt_interrupt_leave(); }
static void native_tick(void) { rt_interrupt_enter(); rt_tick_increase(); rt_interrupt_leave(); }
static void sleep_ticks(unsigned ticks) { rt_thread_delay(ticks); }
static void wake_model(unsigned kind) { if (rt_sem_release(&ready[kind]) != RT_EOK) fault(105); }
static void wait_model(unsigned kind)
{
    if (rt_sem_take(&ready[kind], RT_WAITING_FOREVER) != RT_EOK) fault(105);
}
static int send_frame(unsigned seq) { return rt_mq_send(&packets, &seq, sizeof seq) == RT_EOK; }
static unsigned wait_frame(void)
{
    unsigned seq;
    if (rt_mq_recv(&packets, &seq, sizeof seq, RT_WAITING_FOREVER) != sizeof seq) fault(105);
    return seq;
}

#ifdef F4_MATCHED_IMAGE
static void signal_control(void) { wake_model(CONTROL); }
#endif
static void timer_enable(void)
{
    *(volatile uint8_t *)(0xe000e400+28) = 0x60;
    REG(0xe000e280) = 1u<<28;
    REG(0xe000e100) = 1u<<28;
#ifdef F4_MATCHED_IMAGE
    *(volatile uint8_t *)(0xe000e400+17) = 0x60;
    *(volatile uint8_t *)(0xe000e400+38) = 0x60;
    REG(0xe000e100) = 1u<<17;
    REG(0xe000e104) = 1u<<(38-32);
#endif
}

#ifdef F4_MATCHED_MEMORY
static void native_memory(volatile uint32_t *out)
{
    out[0] = out[1] = 0;
    for (unsigned role = HAR; role <= NATIVE_LAST; ++role) {
        const uint8_t *bottom = threads[role].stack_addr;
        unsigned reserve = threads[role].stack_size, unused = 0;
        while (unused < reserve && bottom[unused] == '#') ++unused;
        out[2+(role-HAR)*2] = reserve;
        out[3+(role-HAR)*2] = reserve - unused;
    }
}
#endif

static void native_start(unsigned har_first)
{
    rt_system_timer_init();
    rt_system_scheduler_init();
    if (rt_sem_init(&ready[HAR], "har-r", 0, RT_IPC_FLAG_PRIO) != RT_EOK
            || rt_sem_init(&ready[ASC], "asc-r", 0, RT_IPC_FLAG_PRIO) != RT_EOK
            || rt_mq_init(&packets, "frames", queue_storage, sizeof(unsigned),
                          sizeof queue_storage, RT_IPC_FLAG_FIFO) != RT_EOK) fault(106);
    if (rt_thread_init(&threads[HAR], "motion", worker, (void *)HAR, har_stack,
                       sizeof har_stack, har_first ? 4 : 5, 1) != RT_EOK
            || rt_thread_init(&threads[ASC], "audio", worker, (void *)ASC, asc_stack,
                              sizeof asc_stack, har_first ? 5 : 4, 1) != RT_EOK
            || rt_thread_init(&threads[UART], "uart", sender, NULL, uart_stack,
                              sizeof uart_stack, 3, 1) != RT_EOK
            || rt_thread_init(&threads[CONTROL], "control", control, NULL, control_stack,
                              sizeof control_stack, 6, 1) != RT_EOK) fault(106);
#ifdef F4_MATCHED_IMAGE
    if (rt_sem_init(&ready[UART], "uart-r", 0, RT_IPC_FLAG_PRIO) != RT_EOK
            || rt_sem_init(&ready[CONTROL], "ctrl-r", 0, RT_IPC_FLAG_PRIO) != RT_EOK
            || rt_thread_init(&threads[SENSOR], "adc", sensor, NULL, sensor_stack,
                              sizeof sensor_stack, 2, 1) != RT_EOK) fault(106);
#endif
    for (unsigned i = HAR; i <= NATIVE_LAST; ++i)
        if (rt_thread_startup(&threads[i]) != RT_EOK) fault(106);
    rt_thread_idle_init();
    rt_thread_defunct_init();
    REG(0xe000e014) = 167999;
    REG(0xe000e018) = 0;
    REG(0xe000e010) = 7;
    rt_system_scheduler_start();
}

#else
#include "FreeRTOS.h"
#include "task.h"
#include "queue.h"

#define NATIVE_SVC vPortSVCHandler
#define NATIVE_PENDSV xPortPendSVHandler
void NATIVE_SVC(void);
void NATIVE_PENDSV(void);
void xPortSysTickHandler(void);

static TaskHandle_t threads[NATIVE_LAST+1];
static QueueHandle_t packets;
static BaseType_t woken;

static unsigned role(const void *task)
{
    for (unsigned i = HAR; i <= NATIVE_LAST; ++i) if (task == threads[i]) return i;
    return 7;
}

static unsigned current_role(void) { return role(xTaskGetCurrentTaskHandle()); }
void sample_task_ready(const void *task) { (void)task; }
void sample_task_switch(const void *task) { edge(DISPATCH, role(task), 0); }
static void native_enter_irq(void) { woken = pdFALSE; }
static void native_leave_irq(void) { portYIELD_FROM_ISR(woken); }
static void native_tick(void) { xPortSysTickHandler(); }
static void sleep_ticks(unsigned ticks) { vTaskDelay(ticks); }
static void wake_model(unsigned kind) { vTaskNotifyGiveFromISR(threads[kind], &woken); }
static void wait_model(unsigned kind)
{
    (void)kind;
#ifdef F4_MATCHED_IMAGE
    ulTaskNotifyTake(pdFALSE, portMAX_DELAY);
#else
    ulTaskNotifyTake(pdTRUE, portMAX_DELAY);
#endif
}
static int send_frame(unsigned seq) { return xQueueSendFromISR(packets, &seq, &woken) == pdPASS; }
static unsigned wait_frame(void)
{
    unsigned seq;
    if (xQueueReceive(packets, &seq, portMAX_DELAY) != pdPASS) fault(105);
    return seq;
}

#ifdef F4_MATCHED_IMAGE
static void signal_control(void) { xTaskNotifyGive(threads[CONTROL]); }
#endif
static void timer_enable(void)
{
    *(volatile uint8_t *)(0xe000e400+28) = 0x60;
    REG(0xe000e280) = 1u<<28;
    REG(0xe000e100) = 1u<<28;
#ifdef F4_MATCHED_IMAGE
    *(volatile uint8_t *)(0xe000e400+17) = 0x60;
    *(volatile uint8_t *)(0xe000e400+38) = 0x60;
    REG(0xe000e100) = 1u<<17;
    REG(0xe000e104) = 1u<<(38-32);
#endif
}

#ifdef F4_MATCHED_MEMORY
static void native_memory(volatile uint32_t *out)
{
    const unsigned sizes[] = {MODEL_STACK, MODEL_STACK, UART_STACK, CONTROL_STACK, 1024};
    out[0] = configTOTAL_HEAP_SIZE;
    out[1] = configTOTAL_HEAP_SIZE - xPortGetMinimumEverFreeHeapSize();
    for (unsigned role = HAR; role <= NATIVE_LAST; ++role) {
        unsigned reserve = sizes[role-HAR];
        out[2+(role-HAR)*2] = reserve;
        out[3+(role-HAR)*2] = reserve - uxTaskGetStackHighWaterMark(threads[role])*sizeof(StackType_t);
    }
}
#endif

static void native_start(unsigned har_first)
{
    packets = xQueueCreate(8, sizeof(unsigned));
    if (!packets || xTaskCreate(worker, "motion", MODEL_STACK/4, (void *)HAR,
                                har_first ? 3 : 2, &threads[HAR]) != pdPASS
            || xTaskCreate(worker, "audio", MODEL_STACK/4, (void *)ASC,
                           har_first ? 2 : 3, &threads[ASC]) != pdPASS
            || xTaskCreate(sender, "uart", UART_STACK/4, NULL, 4, &threads[UART]) != pdPASS
            || xTaskCreate(control, "control", CONTROL_STACK/4, NULL, 1, &threads[CONTROL]) != pdPASS) fault(106);
#ifdef F4_MATCHED_IMAGE
    if (xTaskCreate(sensor, "adc", 256, NULL, 5, &threads[SENSOR]) != pdPASS) fault(106);
#endif
    __asm volatile("cpsie i" ::: "memory");
    vTaskStartScheduler();
}
#endif
