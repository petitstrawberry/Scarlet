# The images of the desktop Scarlet runs in a window of another Scarlet: the
# initramfs of the Linux hosted project, which has no UI suite either, and the
# Desktop bundle on the ext2 root. The Debian userspace of the full bundle is
# left out, so that the image fits on the host's root filesystem.
s:
{
  inherit (s.imagesOf "aarch64-user-linux-minimum") initramfs;
  rootfs = {
    console-root = true;
    format = "ext2";
    output = "rootfs-aarch64-user-scarlet-desktop.ext2";
    layers = [ s.bundles.desktop ];
  };
}
