#include "config.h"
#include "wasm_export.h"
#include <stdint.h>
#include <string.h>

/* With configurable checks disabled, the interpreter always checks bounds. */
#if WASM_DISABLE_HW_BOUND_CHECK == 0 || WASM_CONFIGURABLE_BOUNDS_CHECKS != 0
#error This port requires unconditional software bounds checks
#endif

#define WASM_STACK 4096u
#define WASM_BYTES 65536u
#define MAX_IMAGE 8192u
#define MAX_FUEL 500000u

enum Status {
    OK, STATE, INVALID, IMPORTS, START, MEMORY, EXPORT, SIGNATURE, BUDGET,
    BOUNDS, FUEL, TRAP
};

static _Alignas(8) uint8_t arena[24 * 1024];
/* WAMR can retain pointers into, and modify, the input until unload. */
static _Alignas(8) uint8_t image[MAX_IMAGE];
static wasm_module_t module;
static wasm_module_inst_t instance;
static wasm_exec_env_t exec;
static bool initialized;

static enum Status check_header(const uint8_t *bytes, uint32_t size)
{
    static const uint8_t header[] = { 0, 'a', 's', 'm', 1, 0, 0, 0 };
    if (size < sizeof(header) || size > MAX_IMAGE
        || memcmp(bytes, header, sizeof(header)) != 0)
        return INVALID;

    /* Reject a start section before WAMR can run guest code outside a call. */
    uint32_t pos = sizeof(header);
    while (pos < size) {
        uint8_t id = bytes[pos++];
        uint32_t len = 0;
        uint8_t byte;
        for (unsigned shift = 0; ; shift += 7) {
            if (pos == size) return INVALID;
            byte = bytes[pos++];
            if (shift == 28 && byte > 15) return INVALID;
            len |= (uint32_t)(byte & 127) << shift;
            if ((byte & 128) == 0) break;
        }
        if (len > size - pos) return INVALID;
        if (id == 8) return START;
        pos += len;
    }
    return OK;
}

static enum Status check_exports(wasm_module_t candidate)
{
    int32_t count = wasm_runtime_get_export_count(candidate);
    if (count < 0) return INVALID;
    for (int32_t i = 0; i < count; ++i) {
        wasm_export_t item = { 0 };
        wasm_runtime_get_export_type(candidate, i, &item);
        if (!item.name) return INVALID;
        /* WAMR 2.4.6 can invoke these automatically during instantiation. */
        if (strcmp(item.name, "__post_instantiate") == 0
            || strcmp(item.name, "__wasm_call_ctors") == 0)
            return START;
    }
    return OK;
}

void hepha_wamr_close(void)
{
    if (exec) wasm_runtime_destroy_exec_env(exec);
    if (instance) wasm_runtime_deinstantiate(instance);
    if (module) wasm_runtime_unload(module);
    exec = NULL;
    instance = NULL;
    module = NULL;
}

int hepha_wamr_init(void)
{
    if (initialized) return STATE;
    RuntimeInitArgs options = { 0 };
    options.mem_alloc_type = Alloc_With_Pool;
    options.mem_alloc_option.pool.heap_buf = arena;
    options.mem_alloc_option.pool.heap_size = sizeof(arena);
    initialized = wasm_runtime_full_init(&options);
    return initialized ? OK : MEMORY;
}

void hepha_wamr_destroy(void)
{
    hepha_wamr_close();
    if (initialized) wasm_runtime_destroy();
    initialized = false;
}

int hepha_wamr_load(const uint8_t *bytes, uint32_t size)
{
    if (!initialized || module) return STATE;
    enum Status status = check_header(bytes, size);
    if (status != OK) return status;
    memcpy(image, bytes, size);

    char error[128];
    module = wasm_runtime_load(image, size, error, sizeof(error));
    if (!module) return INVALID;
    int32_t imports = wasm_runtime_get_import_count(module);
    status = imports == 0 ? check_exports(module) : (imports > 0 ? IMPORTS : INVALID);
    if (status == OK) {
        InstantiationArgs options = {
            .default_stack_size = WASM_STACK,
            .host_managed_heap_size = 0,
            .max_memory_pages = 1,
        };
        instance = wasm_runtime_instantiate_ex(module, &options, error, sizeof(error));
        wasm_memory_inst_t mem = instance ? wasm_runtime_get_default_memory(instance) : NULL;
        if (mem && wasm_memory_get_cur_page_count(mem) == 1
            && wasm_memory_get_max_page_count(mem) == 1)
            exec = wasm_runtime_create_exec_env(instance, WASM_STACK);
        status = exec ? OK : MEMORY;
    }
    if (status != OK) hepha_wamr_close();
    return status;
}

int hepha_wamr_call(const char *name, const uint32_t *args, uint32_t count,
                    uint32_t fuel, uint32_t *output)
{
    if (!exec) return STATE;
    if (fuel == 0 || fuel > MAX_FUEL) return BUDGET;
    wasm_function_inst_t function = wasm_runtime_lookup_function(instance, name);
    if (!function) return EXPORT;

    uint32_t values[2] = { 0 };
    if (count > 2 || wasm_func_get_param_count(function, instance) != count
        || wasm_func_get_result_count(function, instance) != 1)
        return SIGNATURE;
    wasm_valkind_t params[2], result;
    wasm_func_get_param_types(function, instance, params);
    wasm_func_get_result_types(function, instance, &result);
    if (result != WASM_I32) return SIGNATURE;
    for (uint32_t i = 0; i < count; ++i) {
        if (params[i] != WASM_I32) return SIGNATURE;
        values[i] = args[i];
    }

    wasm_runtime_set_instruction_count_limit(exec, (int)fuel);
    if (wasm_runtime_call_wasm(exec, function, count, values)) {
        *output = values[0];
        return OK;
    }

    const char *message = wasm_runtime_get_exception(instance);
    enum Status status = TRAP;
    if (message && strstr(message, "out of bounds memory access")) status = BOUNDS;
    else if (message && strstr(message, "instruction limit exceeded")) status = FUEL;
    hepha_wamr_close();
    return status;
}
