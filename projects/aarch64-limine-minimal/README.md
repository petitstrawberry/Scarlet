# AArch64 Limine minimal (Nix-built)

A console-only AArch64 image built entirely by Nix: the `base` and `cli-utils`
bundles in the initramfs and on an ext2 root, with Limine on UEFI.

No step runs Cargo through cargo-scarlet. Separate derivations build:

- the kernel from `../aarch64-limine-full`, with scarlet-sdk's `lib.mkKernel`;
- userspace binaries, in [nix/artifacts.nix](../../nix/artifacts.nix);
- the images, with `lib.mkImage`, which runs `cargo scarlet compose`.

The layers come from each bundle's `artifact.toml`, which uses `input:`
binaries instead of Cargo layers.

```sh
nix build .#scarlet-image-aarch64-limine-minimal
```

The result holds `initramfs.cpio`, `rootfs.ext2`, `esp.img` and `disk.img`.
Userspace edits rebuild only the affected artifacts and the images; the kernel
stays cached.
