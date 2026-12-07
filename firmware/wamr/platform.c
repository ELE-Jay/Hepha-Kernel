#include "platform_api_vmcore.h"

extern uintptr_t meldrt_wamr_stack_bottom(void);
extern uint32_t meldrt_wamr_tick_ms(void);

#define LINEAR_BYTES 65536u
static _Alignas(8) uint8_t linear_memory[LINEAR_BYTES];
static bool mapped;

int bh_platform_init(void) { return 0; }
void bh_platform_destroy(void) {}

/* Runtime allocations use the fixed arena, with no system heap fallback. */
void *os_malloc(unsigned size) { (void)size; return NULL; }
void *os_realloc(void *ptr, unsigned size) { (void)ptr; (void)size; return NULL; }
void os_free(void *ptr) { (void)ptr; }

int os_printf(const char *format, ...) { (void)format; return 0; }
int os_vprintf(const char *format, va_list ap) { (void)format; (void)ap; return 0; }

uint64 os_time_get_boot_us(void) { return (uint64)meldrt_wamr_tick_ms() * 1000; }
korp_tid os_self_thread(void) { return 1; }
uint8 *os_thread_get_stack_boundary(void) { return (uint8 *)meldrt_wamr_stack_bottom(); }

int os_getpagesize(void) { return 4096; }

void *os_mmap(void *hint, size_t size, int prot, int flags, os_file_handle file)
{
    if (hint || size != sizeof(linear_memory) || prot != MMAP_PROT_NONE
        || flags != MMAP_MAP_NONE || file != os_get_invalid_handle() || mapped)
        return NULL;
    memset(linear_memory, 0, sizeof(linear_memory));
    mapped = true;
    return linear_memory;
}

int os_mprotect(void *ptr, size_t size, int prot)
{
    // Mapping requirements only. The interpreter enforces guest bounds.
    return mapped && ptr == linear_memory && size == sizeof(linear_memory)
           && prot == (MMAP_PROT_READ | MMAP_PROT_WRITE) ? BHT_OK : BHT_ERROR;
}

void os_munmap(void *ptr, size_t size)
{
    if (ptr == linear_memory && size == sizeof(linear_memory)) mapped = false;
}

void *os_mremap(void *ptr, size_t old_size, size_t new_size)
{
    (void)ptr;
    (void)old_size;
    (void)new_size;
    return NULL; // The guest has one fixed page.
}

void *_sbrk(ptrdiff_t increment)
{
    (void)increment;
    errno = ENOMEM;
    return (void *)-1;
}

/* Only the inference thread is allowed to enter the interpreter. */
int os_mutex_init(korp_mutex *mutex) { *mutex = 0; return BHT_OK; }
int os_mutex_destroy(korp_mutex *mutex) { return *mutex ? BHT_ERROR : BHT_OK; }
int os_mutex_lock(korp_mutex *mutex)
{
    if (*mutex) return BHT_ERROR;
    *mutex = 1;
    return BHT_OK;
}
int os_mutex_unlock(korp_mutex *mutex)
{
    if (!*mutex) return BHT_ERROR;
    *mutex = 0;
    return BHT_OK;
}
