# RISC-V 64 Limine full (Nix-built)

The full RISC-V 64 image: the SGFX, base and CLI bundles in the initramfs,
and the `full-buildroot` bundle (desktop, Buildroot Linux userspace,
experimental apps and the native Rust toolchain) on an ext2 root, with Limine
on UEFI. [images.nix](images.nix) describes the images; the kernel is
built from this tree by scarlet-sdk's `lib.mkKernel`.

```sh
nix build .#scarlet-image-riscv64-limine-full     # every image
nix build .#scarlet-initramfs-riscv64-limine-full
nix build .#scarlet-rootfs-riscv64-limine-full
nix build .#scarlet-esp-riscv64-limine-full       # boot: root on partition 2
nix build .#scarlet-boot-riscv64-limine-full      # split-boot: root on its own disk
```

## Not on RISC-V 64

These applications' projects publish Scarlet builds for AArch64 only, so their
bundle layers are limited to `aarch64` and the RISC-V 64 images do not contain
them:

- `desktop`: the scarlet-ui widget factory, Carmine, Vellum, Boxcraft and
  Cadence;
- `experimental`: Moonlight, the YouTube clients (`yt`, `yt-gui`), Blitz,
  Resonara, EasyRPG Player and OpenTTD.

Each comes back when its project publishes a `scarlet-riscv64` output and the
`s.only` around its layer is widened.

Also AArch64 only, for reasons of their own:

- Myrica (`desktop`), whose releases are AArch64 only;
- the `rust-analyzer` bundle, whose native runtime acceptance covers AArch64
  only;
- in `scarlet-vulkan`, the SWS client library and the scarlet-ui window
  chrome.
