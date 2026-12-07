MEMORY
{
  FLASH : ORIGIN = 0x08000000, LENGTH = 1024K
  RAM   : ORIGIN = 0x20000000, LENGTH = 128K
  CCM   : ORIGIN = 0x10000000, LENGTH = 64K
}

_stext = ORIGIN(FLASH) + 0x200;

SECTIONS
{
  .rust_heap (NOLOAD) : ALIGN(8192)
  {
    __rust_heap_start = .;
    . += 32K;
    __rust_heap_end = .;
  } > CCM
} INSERT AFTER .uninit;

ASSERT(_stack_start - __euninit >= 8192, "Allow 8 KiB for the Cortex-M handler stack");
