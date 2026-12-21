# The images of the full AArch64 project booted as a Linux Image. QEMU loads
# the kernel and the initramfs itself, so there is no boot partition.
s:
{
  initramfs = {
    format = "newc";
    output = ".scarlet/images/initramfs-aarch64-linuxboot-full.cpio";
    layers = [
      s.bundles.sgfx-native
      s.bundles.base
      s.bundles.cli-utils
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = ".scarlet/images/rootfs-aarch64-linuxboot-full.ext2";
    # Leave room for Wine prefix initialization and installed Windows programs.
    min-size-mib = 8192;
    layers = [
      s.bundles.full
      { kind = "copy"; source = s.here + "/rootfs"; to = "/"; }
    ];
  };
}
