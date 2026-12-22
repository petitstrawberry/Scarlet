# The images of the full AArch64 project booted as a Linux Image: the
# initramfs and root filesystem of aarch64-limine-full, which this project
# boots without UEFI. QEMU loads the kernel and the initramfs itself, so there
# is no boot partition.
s:
{
  inherit (s.imagesOf "aarch64-limine-full") initramfs rootfs;
}
