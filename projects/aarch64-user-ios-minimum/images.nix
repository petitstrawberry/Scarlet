# The images of the iOS Minimum project, built with the iOS userspace ABI
# (nix/abi.nix). The app carries both; the initramfs adds the boot-check
# fixtures to Base and CLI Utilities, and /init is position-independent like
# every guest the app signs.
s:
{
  initramfs = {
    format = "newc";
    output = "initramfs-aarch64-user-ios-minimum.cpio";
    layers = [
      { kind = "copy"; source = s.here + "/initramfs"; to = "/"; }
      s.bundles.base
      s.bundles.cli-utils
      (s.bin "userprogram-ios-init" "init" "/init")
      { kind = "copy"; source = s.files.fixtures + "/lib/libboot-check.so"; to = "/lib/libboot-check.so"; }
      { kind = "copy"; source = s.files.fixtures + "/lib/libboot-check-alt.so"; to = "/lib/libboot-check-alt.so"; }
      { kind = "copy"; source = s.files.fixtures + "/bin/boot-check"; to = "/bin/boot-check"; }
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = "rootfs-aarch64-user-ios-minimum.ext2";
    min-size-mib = 16;
    layers = [
      { kind = "copy"; source = s.here + "/../../bundles/base/fs"; to = "/"; }
      { kind = "copy"; source = s.here + "/rootfs"; to = "/"; }
      { kind = "copy"; source = s.files.caCertificates; to = "/etc/ssl/certs/ca-certificates.crt"; }
    ];
  };
}
