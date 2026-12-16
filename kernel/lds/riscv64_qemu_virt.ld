OUTPUT_ARCH("riscv")
OUTPUT_FORMAT(elf64-littleriscv)
ENTRY(arch_start_kernel);

PHDRS {
  text PT_LOAD FLAGS(5);
  trampoline PT_LOAD FLAGS(7);
  rodata PT_LOAD FLAGS(4);
  data PT_LOAD FLAGS(6);
}

/*
 * Physical identity layout for QEMU virt + OpenSBI direct boot.
 * QEMU encodes the same Kernel: 0x84000000 line, which keeps the image clear
 * of the OpenSBI region at 0x80000000..0x80200000.
 */
MEMORY {
  RAM (rwx) : ORIGIN = 0x84000000, LENGTH = 64M
}

SECTIONS {
    . = ORIGIN(RAM);
    __KERNEL_SPACE_START = .;

    PROVIDE(__SCARLET_KSYMS_START = 0);
    PROVIDE(__SCARLET_KSYMS_END = 0);

    .init : {
        KEEP(*(.init .init.*))
        KEEP(*(.text.arch_start_kernel .text._entry))
    } > RAM :text

    .text : { *(.text .text.*) } > RAM :text

    . = ALIGN(0x1000);
    .trampoline : {
      __TRAMPOLINE_START = .;
      KEEP(*(.trampoline .trampoline.*))
      . = ALIGN(0x1000);
      __TRAMPOLINE_END = .;
    } > RAM :trampoline

    . = ALIGN(0x1000);
    .rodata : { *(.rodata .rodata.*) *(.srodata .srodata.*) } > RAM :rodata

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
    } > RAM :rodata

    .scarlet_ksyms : {
      __SCARLET_KSYMS_START = .;
      KEEP(*(.scarlet_ksyms))
      __SCARLET_KSYMS_END = .;
    } > RAM :rodata

    .lsm_symbols : { KEEP(*(.lsm_symbols)) } > RAM :rodata

    . = ALIGN(0x1000);
    .data : { *(.data .data.*) *(.sdata .sdata.*) } > RAM :data

    .bss (NOLOAD) : {
      __BSS_START = .;
      *(.bss .bss.* .sbss .sbss.* COMMON)
      . = ALIGN(0x1000);
      __BSS_END = .;
    } > RAM :data

    .fdt_reserved (NOLOAD) : {
      . = ALIGN(0x1000);
      __FDT_RESERVED_START = .;
      . += 256K;
      __FDT_RESERVED_END = .;
    } > RAM :data

    __KERNEL_SPACE_END = .;

    /DISCARD/ : {
      *(.eh_frame*)
      *(.note .note.*)
      *(.interp)
    }
}
