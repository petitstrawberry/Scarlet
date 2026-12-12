# The images of the macOS container host: no desktop, only what running
# containers takes. They are built with the iOS userspace ABI (nix/abi.nix):
# like hosted iOS, the macOS runtime leaves x18 to the platform and has
# 16 KiB pages. /init keeps the macOS hosted layout: the kernel does not
# relocate a position-independent first program.
# The root filesystem is Base with the container runtime. Pulled images live
# on the data disk the host attaches beside it (bsp/src/main.rs).
s:
{
  initramfs = {
    format = "newc";
    output = "initramfs-aarch64-containers.cpio";
    layers = [
      s.bundles.base
      (s.bin "userprogram-hosted" "init" "/init")
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = "rootfs-aarch64-containers.ext2";
    min-size-mib = 16384;
    layers = [
      s.bundles.base
      s.bundles.cli-utils
      s.bundles.containers
    ];
  };
}
