#include <stdint.h>

static uint32_t count;

uint32_t add(uint32_t increment)
{
    count += increment;
    return count;
}

uint32_t sum3(uint32_t a, uint32_t b, uint32_t c)
{
    return a + b + c;
}

void __post_instantiate(void) { count = 1; }
