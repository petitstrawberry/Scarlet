OUTPUT_ARCH("riscv")
OUTPUT_FORMAT(elf64-littleriscv)
ENTRY(_sbi_start);

PHDRS {
  text PT_LOAD FLAGS(5);
  trampoline PT_LOAD FLAGS(7);
  rodata PT_LOAD FLAGS(4);
  data PT_LOAD FLAGS(6);
    tls PT_TLS FLAGS(4);
}

SECTIONS {
    /*
     * Physical identity layout for QEMU virt + OpenSBI, clear of the firmware
     * at the start of RAM. The kernel's Linux boot entry runs at its link
     * address. Sections must not name a MEMORY region: region cursors ignore
     * the page alignment assigned to `.`.
     */
    . = 0x84000000;
    __KERNEL_SPACE_START = .;

    PROVIDE(__SCARLET_KSYMS_START = 0);
    PROVIDE(__SCARLET_KSYMS_END = 0);

    .init : { KEEP(*(.init .init.*)) } :text

    .text : { *(.text .text.*) } :text

    . = ALIGN(0x1000);
    .trampoline : {
      __TRAMPOLINE_START = .;
      KEEP(*(.trampoline .trampoline.*))
      . = ALIGN(0x1000);
      __TRAMPOLINE_END = .;
    } :trampoline

    . = ALIGN(0x1000);
    .rodata : { *(.rodata .rodata.*) *(.srodata .srodata.*) } :rodata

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
    /* musl copies this template to the application's thread-local block.
     * TLS_ALIGN in start.c must match the alignment. */
    .tdata : ALIGN(16) {
        __TLS_START = .;
        *(.tdata .tdata.*)
        __TLS_DATA_END = .;
    } :data :tls
    .tbss : {
        *(.tbss .tbss.*)
        __TLS_END = .;
    } :data :tls
    ASSERT(ALIGNOF(.tdata) == 16 && ALIGNOF(.tbss) <= 16, "TLS needs more than 16-byte alignment")
    .init_array : {
        __init_array_start = .;
        KEEP(*(SORT_BY_INIT_PRIORITY(.init_array.*) .init_array))
        __init_array_end = .;
    } :data
    .fini_array : {
        __fini_array_start = .;
        KEEP(*(SORT_BY_INIT_PRIORITY(.fini_array.*) .fini_array))
        __fini_array_end = .;
    } :data
    /* musl reaches its weak symbols through the GOT, which must lie inside
     * the kernel image range. */
    .got : { *(.got .got.plt) } :data
    .data : { *(.data .data.*) *(.sdata .sdata.*) } :data

    .bss (NOLOAD) : {
      __BSS_START = .;
      *(.bss .bss.* .sbss .sbss.* COMMON)
      . = ALIGN(0x1000);
      __BSS_END = .;
    } :data

    .fdt_reserved (NOLOAD) : {
      . = ALIGN(0x1000);
      __FDT_RESERVED_START = .;
      . += 256K;
      __FDT_RESERVED_END = .;
    } :data

    /* The stack of the program's initial thread. The kernel's handlers run on
     * it too, so it is no smaller than a task's kernel stack (64 KiB). */
    .application_stack (NOLOAD) : {
      . = ALIGN(0x1000);
      __APPLICATION_STACK_START = .;
      . += 128K;
      __APPLICATION_STACK_END = .;
    } :data
    __KERNEL_SPACE_END = .;

    /DISCARD/ : {
      *(.eh_frame*)
      *(.note .note.*)
      *(.interp)
    }
}
