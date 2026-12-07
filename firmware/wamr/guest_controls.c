#include <stdint.h>

/* These exports are exercised only as controlled isolation tests. */
uint32_t guest_load(uint32_t address)
{
    return *(volatile uint8_t *)(uintptr_t)address;
}

uint32_t guest_store(uint32_t address, uint32_t value)
{
    *(volatile uint8_t *)(uintptr_t)address = (uint8_t)value;
    return (uint8_t)value;
}

uint32_t guest_grow(uint32_t pages)
{
    return __builtin_wasm_memory_grow(0, pages);
}

uint32_t guest_loop(uint32_t count)
{
    volatile uint32_t progress = 0;
    while (progress != count) ++progress;
    return progress;
}
