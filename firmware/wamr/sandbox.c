#include "wasm_export.h"
#include <stdint.h>
#include <string.h>
#include "guest_images.h"

#define WASM_STACK 4096u
#define WASM_BYTES 65536u
#define SCRATCH_BYTE (WASM_BYTES - 16u)
#define FIRST_FUEL 12000
#define REFINE_FUEL 500000
#define TRAP_FUEL 64

extern uint32_t classify(uint32_t seed);
extern uint32_t refine(uint32_t seed);

static _Alignas(8) uint8_t arena[24 * 1024];
static volatile uint32_t host_control = 0x0e11a11e;
static wasm_module_t module;
static wasm_module_inst_t instance;
static wasm_exec_env_t exec;
static wasm_function_inst_t prediction[2];

enum Admission { INVALID_MODULE, IMPORTS_DENIED, ADMITTED };

static enum Admission admit(uint8_t *image, uint32_t size, wasm_module_t *admitted)
{
    char error[128];
    wasm_module_t candidate = wasm_runtime_load(image, size, error, sizeof(error));
    if (!candidate) return INVALID_MODULE;
    int32_t imports = wasm_runtime_get_import_count(candidate);
    if (imports != 0) {
        wasm_runtime_unload(candidate);
        return imports > 0 ? IMPORTS_DENIED : INVALID_MODULE;
    }
    *admitted = candidate;
    return ADMITTED;
}

static void close_instance(void)
{
    if (exec) wasm_runtime_destroy_exec_env(exec);
    if (instance) wasm_runtime_deinstantiate(instance);
    exec = NULL;
    instance = NULL;
    prediction[0] = prediction[1] = NULL;
}

static bool open_instance(void)
{
    char error[128];
    InstantiationArgs args = {
        .default_stack_size = WASM_STACK,
        .host_managed_heap_size = 0,
        .max_memory_pages = 1,
    };
    instance = wasm_runtime_instantiate_ex(module, &args, error, sizeof(error));
    if (!instance) return false;
    wasm_memory_inst_t memory = wasm_runtime_get_default_memory(instance);
    if (!memory || wasm_memory_get_cur_page_count(memory) != 1) {
        close_instance();
        return false;
    }
    exec = wasm_runtime_create_exec_env(instance, WASM_STACK);
    prediction[0] = wasm_runtime_lookup_function(instance, "classify");
    prediction[1] = wasm_runtime_lookup_function(instance, "refine");
    if (exec && prediction[0] && prediction[1]) return true;
    close_instance();
    return false;
}

static bool call(wasm_function_inst_t function, int fuel, uint32_t count, uint32_t *args)
{
    if (!function || !exec) return false;
    wasm_runtime_set_instruction_count_limit(exec, fuel);
    return wasm_runtime_call_wasm(exec, function, count, args);
}

static bool control(const char *name, int fuel, uint32_t count, uint32_t *args)
{
    return call(wasm_runtime_lookup_function(instance, name), fuel, count, args);
}

/* This boundary copies only scalar inputs and outputs. Any trap invalidates the
 * instance so subsequent requests cannot inherit partially updated guest state. */
int meldrt_sandbox_predict(uint32_t stage, uint32_t seed, uint32_t *result)
{
    if (stage > 1 || (!instance && !open_instance())) return 0;
    uint32_t argument = seed;
    if (!call(prediction[stage], stage == 0 ? FIRST_FUEL : REFINE_FUEL,
              1, &argument)) {
        close_instance();
        return 0;
    }
    *result = argument;
    return 1;
}

uint32_t meldrt_sandbox_start(void)
{
    RuntimeInitArgs options = { 0 };
    options.mem_alloc_type = Alloc_With_Pool;
    options.mem_alloc_option.pool.heap_buf = arena;
    options.mem_alloc_option.pool.heap_size = sizeof(arena);
    if (!wasm_runtime_full_init(&options)) return 0;

    wasm_module_t control_module = NULL;
    enum Admission admission = admit(import_test_wasm, sizeof(import_test_wasm), &control_module);
    if (control_module) wasm_runtime_unload(control_module);
    uint32_t mask = admission == IMPORTS_DENIED ? 8u : 0u;

    if (admit(model_wasm, sizeof(model_wasm), &module) != ADMITTED || !open_instance())
        return mask;

    uint32_t output = 0;
    if (meldrt_sandbox_predict(0, 1, &output) && output == classify(1)) mask |= 1;
    if (!instance) return mask;

    uint32_t args[2] = { SCRATCH_BYTE, 0xa5 };
    if (control("guest_store", TRAP_FUEL, 2, args)) {
        args[0] = SCRATCH_BYTE;
        if (control("guest_load", TRAP_FUEL, 1, args) && args[0] == 0xa5) mask |= 2;
    }
    args[0] = 1;
    if (control("guest_grow", TRAP_FUEL, 1, args) && args[0] == UINT32_MAX) mask |= 16;

    args[0] = WASM_BYTES;
    args[1] = 0x7a;
    if (!control("guest_store", TRAP_FUEL, 2, args)) {
        const char *trap = wasm_runtime_get_exception(instance);
        if (trap && strstr(trap, "out of bounds memory") && host_control == 0x0e11a11e)
            mask |= 4;
    }
    close_instance();
    if (!open_instance()) return mask;
    args[0] = SCRATCH_BYTE;
    if (control("guest_load", TRAP_FUEL, 1, args) && args[0] == 0) mask |= 64;

    args[0] = UINT32_MAX;
    if (!control("guest_loop", TRAP_FUEL, 1, args)) {
        const char *trap = wasm_runtime_get_exception(instance);
        if (trap && strstr(trap, "instruction")) mask |= 32;
    }
    close_instance();
    if (meldrt_sandbox_predict(1, 2, &output) && output == refine(2)
        && host_control == 0x0e11a11e)
        mask |= 128;
    return mask;
}
