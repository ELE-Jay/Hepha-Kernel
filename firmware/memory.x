MEMORY
{
  FLASH : ORIGIN = DEFINED(HEPHA_SRAM_LOAD) ? 0x20000000 : 0x08000000,
          LENGTH = DEFINED(HEPHA_VISION_SRAM) ? 124K : (DEFINED(HEPHA_SRAM_LOAD) ? 109K : 1024K)
  RAM   : ORIGIN = DEFINED(HEPHA_VISION_SRAM) ? 0x2001f000 : (DEFINED(HEPHA_SRAM_LOAD) ? 0x2001b400 : 0x20000000),
          LENGTH = DEFINED(HEPHA_VISION_SRAM) ? 4K : (DEFINED(HEPHA_SRAM_LOAD) ? 19K : 128K)
  CCM   : ORIGIN = 0x10000000, LENGTH = 64K
}

_stext = ORIGIN(FLASH) + 0x200;
_stack_start = DEFINED(HEPHA_VISION_SRAM) ? ORIGIN(CCM) + LENGTH(CCM) : ORIGIN(RAM) + LENGTH(RAM);
_stack_end = DEFINED(HEPHA_RESOURCE_LAYOUT) ? _stack_start - 8192 :
             (DEFINED(HEPHA_VISION_SRAM) ? __vision_heap_end : __euninit);

SECTIONS
{
  .rust_heap (NOLOAD) : ALIGN(8192)
  {
    __rust_heap_start = .;
    . += (DEFINED(HEPHA_SENSOR_REPLAY) || DEFINED(HEPHA_VISION_SRAM)) ? 16K : 32K;
    __rust_heap_end = .;
  } > CCM
  .sensor_trace (NOLOAD) : ALIGN(4) { *(.sensor_trace) } > CCM
  .vision_heap (NOLOAD) : ALIGN(8)
  {
    *(.vision_heap)
    __vision_heap_end = .;
  } > CCM
  .model_workspace (NOLOAD) : ALIGN(16) { *(.model_workspace) } > CCM
  .har_arena (NOLOAD) : ALIGN(16)
  {
    *(.har_arena)
    __har_arena_end = .;
  } > RAM
  .model_blobs : ALIGN(16) { *(.model_blobs) } > FLASH
} INSERT AFTER .uninit;

ASSERT(DEFINED(HEPHA_VISION_SRAM) || _stack_start - __euninit >= 8192,
       "Allow 8 KiB for the Cortex-M handler stack");
ASSERT(DEFINED(HEPHA_VISION_SRAM) || _stack_start - __har_arena_end >= 4096,
       "HAR arena overlaps the handler stack");
ASSERT(!DEFINED(HEPHA_VISION_SRAM) || _stack_start - __vision_heap_end >= 8192,
       "NNoM heap overlaps the CCM handler stack");
