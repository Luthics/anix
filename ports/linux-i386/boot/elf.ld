ENTRY(_start)
PHDRS {
    text PT_LOAD FILEHDR PHDRS FLAGS(5);
    data PT_LOAD FLAGS(6);
}
SECTIONS {
    . = 0x08048000 + SIZEOF_HEADERS;
    .text : { KEEP(*(.text.entry)) *(.text*) *(.rodata*) } :text
    . = ALIGN(4096);
    .data : { BYTE(0); *(.data*) *(.got*) } :data
    .bss : { *(.bss*) *(COMMON) } :data
    /DISCARD/ : { *(.note*) *(.eh_frame*) *(.comment*) }
}
