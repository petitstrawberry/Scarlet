# The images of the full RISC-V 64 Limine project.
s:
{
  initramfs = {
    format = "newc";
    output = ".scarlet/images/initramfs-riscv64-full.cpio";
    layers = [
      s.bundles.sgfx-native
      s.bundles.base
      s.bundles.cli-utils
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = ".scarlet/images/rootfs-riscv64-full.ext2";
    layers = [
      s.bundles.full-buildroot
      { kind = "copy"; source = s.here + "/rootfs/root"; to = "/root"; }
    ];
  };
  boot = {
    format = "limine-uefi";
    output = ".scarlet/images/esp-riscv64-full.img";
    cmdline = "console=ttyS0 root=/dev/vblk0p2 rootfstype=ext2";
    deps = [ "initramfs" ];
    layers = [
      { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; }
    ];
  };
  # The same boot partition for a root filesystem on its own disk, as the
  # AArch64 full project's split-boot image.
  split-boot = {
    format = "limine-uefi";
    output = ".scarlet/images/esp-split-riscv64-full.img";
    cmdline = "console=ttyS0 root=/dev/vblk0 rootfstype=ext2 rootwait";
    deps = [ "initramfs" ];
    layers = [
      { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; }
    ];
  };
  disk = {
    format = "gpt";
    output = ".scarlet/images/limine-riscv64-full.img";
    deps = [ "boot" "rootfs" ];
    partitions = [
      { source = "boot"; name = "SCARLET_BOOT"; type = "efi-system"; }
      { source = "rootfs"; name = "SCARLET_ROOT"; type = "linux-filesystem"; }
    ];
  };
}
