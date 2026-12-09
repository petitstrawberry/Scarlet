# The images of the AArch64 macOS hosted full project, which run_macos.sh
# passes to the hosted kernel. The initramfs's /init is linked for the hosted
# address-space layout; the root filesystem adds the guest half of the hosted
# SGFX driver to the full bundle.
#
# The macOS runtime rewrites guest instructions that use x18 when it runs
# them, so the guest binaries are the ordinary Scarlet ones.
s:
{
  initramfs = {
    format = "newc";
    output = "initramfs-aarch64-full.cpio";
    layers = [
      s.bundles.sgfx-native
      s.bundles.base
      s.bundles.cli-utils
      (s.bin "userprogram-hosted" "init" "/init")
    ];
  };
  rootfs = {
    console-root = true;
    format = "ext2";
    output = "rootfs-aarch64-full.ext2";
    # Leave room for Wine prefix initialization and installed Windows programs.
    min-size-mib = 8192;
    layers = [
      s.bundles.full
      { kind = "copy"; source = s.here + "/rootfs"; to = "/"; }
      (s.lib "sgfx-hosted" "sgfx_hosted" "/lib/sgfx/libsgfx_hosted.so")
      { kind = "copy"; source = s.here + "/bsp/sgfx-driver/hosted-wgpu.sgfx-driver"; to = "/lib/sgfx/hosted-wgpu.sgfx-driver"; }
    ];
  };
}
