# The images of the x86-64 Limine desktop project.
s:
{
  initramfs = {
    format = "newc";
    output = ".scarlet/images/initramfs-x86_64-desktop.cpio";
    layers = [
      s.bundles.sgfx-native
      s.bundles.base
      s.bundles.cli-utils
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = ".scarlet/images/rootfs-x86_64-desktop.ext2";
    # Leave room for the user's files.
    min-size-mib = 2048;
    layers = [
      s.bundles.desktop
      { kind = "copy"; source = s.here + "/rootfs/root"; to = "/root"; }
    ];
  };
  boot = {
    format = "limine-uefi";
    output = ".scarlet/images/esp-x86_64-desktop.img";
    cmdline = "console=ttyS0 root=/dev/vblk0p2 rootfstype=ext2";
    deps = [ "initramfs" ];
    layers = [
      { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; }
    ];
  };
  # The same boot partition for a root filesystem on its own disk, as
  # `nix run .#run-x86_64-limine-desktop` boots it. The runner puts that disk
  # in the first PCI slot of the two, so it is vblk0.
  split-boot = {
    format = "limine-uefi";
    output = ".scarlet/images/esp-split-x86_64-desktop.img";
    cmdline = "console=ttyS0 root=/dev/vblk0 rootfstype=ext2 rootwait";
    deps = [ "initramfs" ];
    layers = [
      { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; }
    ];
  };
  disk = {
    format = "gpt";
    output = ".scarlet/images/limine-x86_64-desktop.img";
    deps = [ "boot" "rootfs" ];
    partitions = [
      { source = "boot"; name = "SCARLET_BOOT"; type = "efi-system"; }
      { source = "rootfs"; name = "SCARLET_ROOT"; type = "linux-filesystem"; }
    ];
  };
}
