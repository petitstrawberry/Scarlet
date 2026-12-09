# The images of the AArch64 Linux hosted minimum project: the regular /init
# without the UI suite in the initramfs, and Base with CLI utilities on the
# ext2 root. run_linux.sh passes both to the hosted kernel.
s:
{
  initramfs = {
    format = "newc";
    output = "initramfs-aarch64-user-linux-minimum.cpio";
    layers = [
      { kind = "copy"; source = s.here + "/initramfs"; to = "/"; }
      (s.bin "userprogram-console" "init" "/init")
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = "rootfs-aarch64-user-linux-minimum.ext2";
    layers = [
      s.bundles.base
      s.bundles.cli-utils
    ];
  };
}
