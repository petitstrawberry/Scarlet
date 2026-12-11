# The images of the macOS container host: no desktop, only what running
# containers takes. The initramfs's /init is linked for the hosted
# address-space layout; the root filesystem is Base with the container
# runtime. Pulled images live on it, so it gets room for them.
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
