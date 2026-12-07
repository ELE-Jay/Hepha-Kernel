#include <stdint.h>

static uint32_t count;

uint32_t add(uint32_t increment)
{
    count += increment;
    return count;
}

uint64_t wide(uint64_t value)
{
    return value;
}

void __post_instantiate(void) { count = 1; }
