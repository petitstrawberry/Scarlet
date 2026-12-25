OUTPUT_ARCH(riscv)
ENTRY(_start)

SECTIONS
{
    . = 0x84000000;

    .text : {
        *(.text.init)
        *(.text .text.*)
    }

    .rodata : { *(.rodata .rodata.* .srodata .srodata.*) }
    .data : { *(.data .data.* .sdata .sdata.*) }
    .bss : { *(.sbss .sbss.* .bss .bss.* COMMON) }

    /DISCARD/ : {
        *(.eh_frame)
        *(.comment)
    }
}
