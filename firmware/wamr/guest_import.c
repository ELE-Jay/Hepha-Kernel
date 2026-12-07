#include <stdint.h>

__attribute__((import_module("host"), import_name("read_register")))
extern uint32_t read_register(uint32_t address);

uint32_t request_register(uint32_t address)
{
    return read_register(address);
}
