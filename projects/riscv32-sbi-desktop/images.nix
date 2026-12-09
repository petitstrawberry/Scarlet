# The images of the RV32GC SBI desktop project. QEMU loads the kernel and the
# initramfs directly through OpenSBI, so there is no boot partition.
#
# Console only for now: the desktop needs SGFX, which has no 32-bit Scarlet
# API (see README.md).
s:
{
  initramfs = {
    format = "newc";
    output = ".scarlet/images/initramfs-riscv32-sbi-desktop.cpio";
    layers = [
      s.bundles.base
      s.bundles.cli-utils
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = ".scarlet/images/rootfs-riscv32-sbi-desktop.ext2";
    layers = [
      s.bundles.base
      s.bundles.cli-utils
      { kind = "copy"; source = s.here + "/rootfs"; to = "/"; }
    ];
  };
}
