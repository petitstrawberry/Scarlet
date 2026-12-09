# The images of the iOS Desktop project, built with the iOS userspace ABI
# (nix/abi.nix): Minimum's initramfs with the SGFX runtime, and the Desktop
# bundle on the root filesystem with the macOS project's hosted SGFX guest
# driver, since the iOS BSP supplies the same host GPU interface.
s:
let
  minimum = s.here + "/../aarch64-user-ios-minimum";
  init = s.bin "userprogram-ios-init" "init" "/init";
in
{
  initramfs = {
    format = "newc";
    output = "initramfs-aarch64-user-ios-desktop.cpio";
    layers = [
      s.bundles.sgfx-native
      { kind = "copy"; source = minimum + "/initramfs"; to = "/"; }
      s.bundles.base
      s.bundles.cli-utils
      init
      { kind = "copy"; source = s.files.fixtures + "/lib/libboot-check.so"; to = "/lib/libboot-check.so"; }
      { kind = "copy"; source = s.files.fixtures + "/lib/libboot-check-alt.so"; to = "/lib/libboot-check-alt.so"; }
      { kind = "copy"; source = s.files.fixtures + "/bin/boot-check"; to = "/bin/boot-check"; }
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = "rootfs-aarch64-user-ios-desktop.ext2";
    layers = [
      s.bundles.desktop
      # Base also installs /init on the root filesystem; keep it signable.
      init
      { kind = "copy"; source = s.files.caCertificates; to = "/etc/ssl/certs/ca-certificates.crt"; }
      (s.lib "sgfx-hosted" "sgfx_hosted" "/lib/sgfx/libsgfx_hosted.so")
      { kind = "copy"; source = s.files.hostedSgfxDriver; to = "/lib/sgfx/hosted-wgpu.sgfx-driver"; }
    ];
  };
}
