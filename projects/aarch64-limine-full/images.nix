# The images of the full AArch64 Limine project.
s:
{
  initramfs = {
    format = "newc";
    output = ".scarlet/images/initramfs-aarch64-full.cpio";
    layers = [
      s.bundles.sgfx-native
      s.bundles.base
      s.bundles.cli-utils
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = ".scarlet/images/rootfs-aarch64-full.ext2";
    # Leave room for Wine prefix initialization and installed Windows programs.
    min-size-mib = 8192;
    layers = [
      s.bundles.full
      { kind = "copy"; source = s.here + "/rootfs"; to = "/"; }
      # For a kernel that runs as a program of another Scarlet.
      (s.lib "sgfx-hosted" "sgfx_hosted" "/lib/sgfx/libsgfx_hosted.so")
      { kind = "copy"; source = s.files.hostedSgfxDriver; to = "/lib/sgfx/hosted.sgfx-driver"; }
    ];
  };
  boot = {
    format = "limine-uefi";
    output = ".scarlet/images/esp-aarch64-full.img";
    cmdline = "console=ttyS0 root=/dev/vblk0p2 rootfstype=ext2";
    deps = [ "initramfs" ];
    layers = [
      { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; }
    ];
  };
  # The same boot partition for a root filesystem on its own disk, as
  # `nix run .#run-aarch64-limine-full` boots it (docs/development/qemu.md).
  # That disk is the virtio-mmio rootfs drive, which is probed before the
  # boot disk on PCI and so is vblk0.
  split-boot = {
    format = "limine-uefi";
    output = ".scarlet/images/esp-split-aarch64-full.img";
    cmdline = "console=ttyS0 root=/dev/vblk0 rootfstype=ext2 rootwait";
    deps = [ "initramfs" ];
    layers = [
      { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; }
    ];
  };
  disk = {
    format = "gpt";
    output = ".scarlet/images/limine-aarch64-full.img";
    deps = [ "boot" "rootfs" ];
    partitions = [
      { source = "boot"; name = "SCARLET_BOOT"; type = "efi-system"; }
      { source = "rootfs"; name = "SCARLET_ROOT"; type = "linux-filesystem"; }
    ];
  };
}
