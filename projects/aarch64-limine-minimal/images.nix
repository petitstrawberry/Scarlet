# Minimal AArch64 Limine images built by Nix; see README.md.
s:
{
  initramfs = {
    format = "newc";
    output = "initramfs.cpio";
    layers = [
      s.bundles.base
      s.bundles.cli-utils
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = "rootfs.ext2";
    layers = [
      s.bundles.base
      s.bundles.cli-utils
    ];
  };
  boot = {
    format = "limine-uefi";
    output = "esp.img";
    cmdline = "console=ttyS0 root=/dev/vblk0p2 rootfstype=ext2";
    deps = [ "initramfs" ];
    layers = [
      { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; }
    ];
  };
  disk = {
    format = "gpt";
    output = "disk.img";
    deps = [ "boot" "rootfs" ];
    partitions = [
      { source = "boot"; name = "SCARLET_BOOT"; type = "efi-system"; }
      { source = "rootfs"; name = "SCARLET_ROOT"; type = "linux-filesystem"; }
    ];
  };
}
