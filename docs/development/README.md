# Scarlet development

This guide covers the development environment and build/run tasks for this
repository. The tasks are defined in the root [Makefile.toml](../../Makefile.toml).
For SDK commands, project manifests, and image composition, see the separate
[project tooling guide](../build-system/README.md).
For the Debian AArch64 image's Windows userspace bring-up, see
[Box64 and Wine](box64-wine.md).

## Development environment

Use the Nix development shell from the Scarlet repository root:

```sh
nix develop
```

With `direnv` and `nix-direnv`, entering the checkout can be reduced to:

```sh
direnv allow
```

Manual setup is not the supported path. It must provide an equivalent Scarlet
Rust toolchain, `cargo-make`, `cargo-scarlet`, QEMU, cross tools, filesystem
image tools, firmware paths, fontconfig, and the other tools described in
[flake.nix](../../flake.nix).

## Build and run

Run these tasks from the Scarlet repository root in the Nix development shell:

AArch64 currently receives more runtime validation and is the recommended
starting point. The default `full` bundle uses Debian userspace; its pinned
release currently supports AArch64 only. The RISC-V full project selects
`full-buildroot`, which combines the same desktop and applications with
Buildroot userspace. `full-buildroot` supports both AArch64 and RISC-V 64.

```sh
# Build kernel and core user components (image composition is separate).
cargo make build-aarch64
cargo make build-riscv64

# AArch64 full and microvm, built by Nix: make a root filesystem disk once,
# then run with it.
cargo make new-rootfs-aarch64
cargo make run-aarch64
cargo make run-aarch64-linuxboot   # the same disk, booted as a Linux Image
cargo make new-rootfs-aarch64-microvm
cargo make run-aarch64-microvm

# Build the kernel and run it through the project runner.
cargo make run-riscv64
```

The `build-*` tasks do not compose the complete project image.
`run-aarch64` and `new-rootfs-aarch64` are `nix run .#run-aarch64-limine-full`
and `nix run .#new-rootfs-aarch64-full`, and the `-microvm` tasks the same for
`aarch64-limine-microvm`: running builds only the kernel and boot
partition, and the disk keeps the guest's writes across runs. See
[running the Nix-built image](qemu.md#running-the-nix-built-image). The other
`run-*` tasks build the kernel and launch the runner on the images in the
project's `.scarlet/images`, which Nix builds (`nix build
.#scarlet-image-<project>`); `run-debug-*` selects the debug kernel. The `debug-aarch64` and `debug-riscv64` tasks start QEMU paused
with a GDB server. See [userspace development](../userspace/README.md) for
application-only builds.

## QEMU

The [RV32GC SBI desktop project](../../projects/riscv32-sbi-desktop/README.md)
adds `build-riscv32`, `image-riscv32`, and `run-riscv32` tasks. See its README
for the OpenSBI boot flow and runner settings.

Full projects open a QEMU GUI by default: Cocoa on macOS, or GTK (with SDL as
the fallback) on Linux when `DISPLAY` or `WAYLAND_DISPLAY` is set. The Linux
runner checks which backends the selected QEMU supports. Without a local GUI
session or supported GUI backend, it keeps the VNC display (`vnc=:0`). Serial
output stays in the terminal. The same selection applies to debug runs.
Local GUI defaults include `gl=on` and `virtio-gpu-gl-pci`, independently of
whether the CPU uses TCG, KVM, or HVF. Cocoa also enables `retina=on` and
`full-grab=on` by default. GTK uses `grab-on-hover=on` to grab keyboard input
while the pointer is over the guest display. VNC and non-GL displays keep
`virtio-gpu-pci`. The GPU-less microvm project remains headless by default.

Full projects use 4 vCPUs by default; microvm uses 1. `SCARLET_QEMU_SMP`
overrides either default. These are fixed defaults, not based on the host's
CPU count.

The AArch64 full runner uses HVF by default on an Apple Silicon Mac that can
run Hypervisor.framework guests, and TCG everywhere else. The RISC-V full and
microvm runners default to TCG on every host. Select another accelerator with
`SCARLET_QEMU_ACCEL`:

```sh
# AArch64 Linux host with usable KVM, AArch64 guest.
SCARLET_QEMU_ACCEL=kvm cargo make run-aarch64

# Apple Silicon macOS, without HVF.
SCARLET_QEMU_ACCEL=tcg cargo make run-aarch64
```

Use TCG for AArch64 or RISC-V guests on x86 hosts. An accelerator that fails,
the default included, is not retried with another. The microvm project's
nested-guest workflow also defaults to TCG.

See [QEMU runner configuration](qemu.md) for KVM/HVF prerequisites, display
examples, and the environment-variable reference, including per-project
defaults and limitations.

## Cross C compiler selection

The Nix development shell and Docker image provide unwrapped Clang as
`TARGET_CC`, the cc-rs fallback for cross compilation. Native C builds keep
using `HOST_CC`/`CC` and the Nix compiler wrapper. Avoid exporting global
`CC_<target>` defaults: they override application settings in Cargo's `[env]`
table, including `yt-for-scarlet`'s cross GCC selection.

Applications can select a different cross compiler with `CC_<target>` in
their own `.cargo/config.toml`; cc-rs checks that before `TARGET_CC`. This
controls C headers and compilation only, not Rust `std` support. The existing
`cargo make test-cross-cc` task checks Scarlet targets, application overrides,
and native compiler selection in the Nix shell. After updating the flake,
reload direnv or re-enter the shell to discard old environment variables.

## Formatting, linting, and tests

Run these from the repository root in the Nix development shell:

```sh
# Formatting
cargo make fmt
cargo make fmt-check

# Clippy
cargo make clippy-aarch64
cargo make clippy-riscv64

# Kernel tests
cargo make test-aarch64
cargo make test-riscv64
cargo make test-x86_64
```

The root test tasks run the kernel tests under QEMU and require the same Nix
shell environment as normal runs. CI currently expects `test-aarch64`,
`test-riscv64` and `test-x86_64` to pass. To run an individual kernel test:

```sh
cd kernel
cargo test --target targets/aarch64-unknown-none-elf.json test_name
```

## Rust documentation

From the repository root:

```sh
cargo make doc-aarch64
cargo make doc-kernel
cargo make doc-userlib
```

## See also

- [Project tooling](../build-system/README.md)
- [Kernel development](../kernel/README.md)
- [Userspace development](../userspace/README.md)
- [Distribution model](../architecture/distro-model.md)
