# The images of the AArch64 microvm project: a hypervisor kernel whose /init
# starts Firecracker, and a root disk holding Buildroot Linux, Firecracker and
# its guest.
s:
let
  init = s.bin "userprogram" "microvm-init" "/init";
in
{
  initramfs = {
    format = "newc";
    output = ".scarlet/images/initramfs-aarch64-microvm.cpio";
    layers = [
      s.bundles.sgfx-native
      s.bundles.base
      init
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = ".scarlet/images/rootfs-aarch64-microvm.ext2";
    layers = [
      s.bundles.sgfx-native
      s.bundles.base
      init
      s.bundles.buildroot
      { kind = "copy"; source = s.files.firecracker; to = "/systems/linux-aarch64/usr/bin/firecracker"; }
      { kind = "copy"; source = s.here + "/rootfs/systems"; to = "/systems"; }
    ];
  };
  boot = {
    format = "limine-uefi";
    output = ".scarlet/images/limine-aarch64-microvm.img";
    cmdline = "console=ttyAMA0 root=/dev/vblk0 rootfstype=ext2 rootwait";
    deps = [ "initramfs" ];
    layers = [
      { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; }
    ];
  };
}
