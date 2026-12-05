ENTRY(_start)
SECTIONS {
    . = 0;
    .text : {
        KEEP(*(.text.entry))
        *(.text*) *(.rodata*) *(.data*) *(.got*)
    }
    . = ALIGN(4096);
    .bss : { *(.bss*) *(COMMON) }
    /DISCARD/ : { *(.note*) *(.eh_frame*) *(.comment*) }
}
