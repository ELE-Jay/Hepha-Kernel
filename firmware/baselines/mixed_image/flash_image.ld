ENTRY(Reset_Handler)
MEMORY {
  CODE (rx) : ORIGIN = 0x08000000, LENGTH = 1024K
  RAM (rw) : ORIGIN = 0x20000000, LENGTH = 128K
}
_stack_top = ORIGIN(RAM) + LENGTH(RAM);
SECTIONS {
  .vectors : { KEEP(*(.vectors)) } > CODE
  .text : { *(.text*) *(.rodata*) *(.ARM.extab*) } > CODE
  .ARM.exidx : { *(.ARM.exidx*) } > CODE
  .data : {
    . = ALIGN(8); _data_begin = .; *(.data*)
    . = ALIGN(8); _data_end = .;
  } > RAM AT > CODE
  _data_load = LOADADDR(.data);
  .bss (NOLOAD) : {
    . = ALIGN(8); _bss_begin = .; *(.bss*) *(COMMON)
    . = ALIGN(8); _bss_end = .;
  } > RAM
  end = ALIGN(8);
  ASSERT(end + 8192 < _stack_top, "Image and kernel objects overlap handler stack")
}
