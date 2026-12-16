# RISC-V 64 QEMU virt unikernel BSP

Direct-boot (OpenSBI + QEMU `virt`) BSP for unikernel images. The BSP owns the
temporary boot stack, serial console backend selection, and the explicit
minimal driver set:

- UART0: NS16550-compatible polling console at `0x1000_0000`
- Interrupt controllers: SBI TIME timer and SBI IPI software interrupts
  (QEMU `virt` ACLINT is M-mode/OpenSBI owned and not S-mode accessible), plus
  PLIC at `0x0c00_0000` for external interrupts

The kernel has no unikernel-specific driver list; `bsp::init_platform()` calls
the existing driver implementations directly. Applications call
`init_platform()` at the start of `scarlet_unikernel_main`.

The kernel target spec is `kernel/targets/riscv64gc-unknown-none-elf-qemu-virt.json`
(linker script `kernel/lds/riscv64_qemu_virt.ld`). The image is linked at its
physical identity load address `0x84000000`.

Example QEMU run (after building an ELF linked with that spec):

```sh
qemu-system-riscv64 \
  -machine virt -m 1G -smp 1 -nographic \
  -bios default \
  -kernel <image.elf>
```

The process exits through SBI SRST shutdown when the application calls
`exit_group(0)`.
