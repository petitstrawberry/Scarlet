OUTPUT_ARCH("aarch64")
ENTRY(_head)

PHDRS {
    text PT_LOAD FLAGS(5);
    trampoline PT_LOAD FLAGS(7);
    rodata PT_LOAD FLAGS(4);
    data PT_LOAD FLAGS(6);
}

SECTIONS {
    /*
     * The kernel's virtual address, as with Limine. The loader may put the
     * Image at any page in RAM; the entry moves it to a 2 MiB boundary and maps
     * it here. The header must come first.
     */
    . = 0xffffffff80000000;
    __KERNEL_SPACE_START = .;
    .head : {
        KEEP(*(.head.text.header))
        *(.head.text.entry .head.text.entry.*)
    } :text
    .init : { *(.init .init.*) } :text
    .text : { *(.text .text.*) } :text
    . = ALIGN(0x1000);
    .trampoline : {
        __TRAMPOLINE_START = .;
        *(.trampoline .trampoline.*)
        . = ALIGN(0x1000);
        __TRAMPOLINE_END = .;
    } :trampoline
    . = ALIGN(0x1000);
    .rodata : { *(.rodata .rodata.*) } :rodata
    . = ALIGN(8);
    .initcall : {
        __INITCALL_START = .;
        __INITCALL_EARLY_START = .;
        KEEP(*(.initcall.early))
        __INITCALL_EARLY_END = .;
        __INITCALL_DRIVER_START = .;
        KEEP(*(.initcall.driver))
        __INITCALL_DRIVER_END = .;
        __INITCALL_LATE_START = .;
        KEEP(*(.initcall.late))
        __INITCALL_END = .;
    } :rodata
    .scarlet_ksyms : {
        __SCARLET_KSYMS_START = .;
        KEEP(*(.scarlet_ksyms))
        __SCARLET_KSYMS_END = .;
    } :rodata
    .lsm_symbols : { KEEP(*(.lsm_symbols)) } :rodata
    . = ALIGN(0x1000);
    .data : { *(.data .data.*) } :data
    .bss (NOLOAD) : {
        __BSS_START = .;
        *(.bss .bss.* COMMON)
        . = ALIGN(0x1000);
        __BSS_END = .;
    } :data
    .fdt_reserved (NOLOAD) : {
        __FDT_RESERVED_START = .;
        . += 2M;
        __FDT_RESERVED_END = .;
    } :data
    /* The tables that map the image before .bss is cleared. */
    .boot_stub_tables (NOLOAD) : ALIGN(0x1000) {
        KEEP(*(.boot_stub_tables))
    } :data
    __KERNEL_SPACE_END = .;
    __KERNEL_IMAGE_SIZE = __KERNEL_SPACE_END - __KERNEL_SPACE_START;
    ASSERT(_head == __KERNEL_SPACE_START, "Image header must be first")
    ASSERT(__IMAGE_MOVE_END <= __KERNEL_SPACE_START + 0x1000, "The code that moves the image must be in its first page")
    /* With 256 MiB of RAM or more, QEMU loads the initramfs and the FDT from
     * 128 MiB into it, and the Image at 2 MiB. */
    ASSERT(__KERNEL_IMAGE_SIZE + 0x200000 <= 0x7e00000, "Kernel overlaps QEMU's FDT")
    /DISCARD/ : {
        *(.eh_frame*)
        *(.note .note.*)
        *(.interp)
    }
}
