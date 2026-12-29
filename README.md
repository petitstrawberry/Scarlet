<div align="center">

<h1>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/logo/scarlet-logo-dark.svg">
  <img src="docs/assets/logo/scarlet-logo.svg" alt="Scarlet" height="120">
</picture>
</h1>

**A Rust operating system kernel and its reference distribution: one kernel, from full desktop to unikernel, on hardware or on another OS.**

[![Version](https://img.shields.io/badge/version-1.0.1-blue.svg)](https://github.com/petitstrawberry/Scarlet)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![AArch64](https://img.shields.io/badge/arch-AArch64-orange)](https://www.arm.com/)
[![RISC-V](https://img.shields.io/badge/arch-RISC--V%2064-green)](https://riscv.org/)
[![Ask DeepWiki](https://deepwiki.com/badge.svg)](https://deepwiki.com/petitstrawberry/Scarlet)

<img src="docs/assets/screenshots/scarlet-desktop.png" alt="Scarlet 1.0.0 Akane desktop with Boxcraft, Files, Terminal, Clock, and Video Player" width="900">

</div>

## Overview

Scarlet is an operating system written primarily in Rust. This repository holds
the kernel and its reference distribution: native userland, a graphical desktop,
drivers, and the bundles that are composed into bootable images.

The 1.0 release is named **Scarlet 1.0 "Akane"**.

Each ABI's system calls are translated onto the same kernel objects, so
Scarlet-native, Linux and xv6 programs share one file system, one network and
one desktop, with no virtual machine between them.

## What runs on Scarlet

- [Native applications](docs/userspace/README.md): Rust with the normal `std`
  library, and C or C++ on Scarlet's own libc. The Rust toolchain also runs on
  Scarlet itself.
- [Linux programs](docs/abi/README.md): unmodified Linux binaries on the Linux
  ABI. The `full` AArch64 image carries a Debian userspace; Buildroot is used on
  RISC-V.
- Linux GUI applications, through the
  [Wayland bridge](docs/graphics/wayland-bridge.md), next to native windows.
- [Windows programs](docs/development/box64-wine.md): 64-bit console programs
  through Box64 and Wine.
- [Containers](docs/container/images.md): `scbox` pulls OCI images from
  registries such as Docker Hub and runs containers of them.
- [Virtual machines](docs/hypervisor/README.md): Scarlet is the host. SHV, its
  Type-2 hypervisor, has a native VMM and a Linux `/dev/kvm` interface, so
  unmodified Firecracker, crosvm and kvmtool run on Scarlet.

## Same kernel, other uses

The kernel is not tied to the desktop image, or to booting on a machine:

- [A process on another OS](docs/architecture/user-mode-kernel.md): the kernel
  builds as an ordinary program for Apple Silicon macOS, iOS and AArch64 Linux,
  and runs the same userland there, with the desktop on macOS and iOS.
- [scbox for macOS](projects/aarch64-user-macos-containers/README.md): Linux
  containers on macOS without a VM, usable from the `docker` CLI.
  `nix run .#scbox -- run -it alpine sh`
- [uni-scarlet](https://github.com/petitstrawberry/uni-scarlet): unikernels.
  One application, built from unmodified source, linked with only the
  [kernel parts](docs/kernel/unikernel.md) it calls.
- [Real hardware](#hardware-support): experimental projects for Apple Silicon,
  a Chromebook and the Nintendo Switch.

## Building blocks

- [Desktop](#desktop): virtual desktops, an application launcher, and native
  applications using [ScarletUI](https://github.com/petitstrawberry/scarlet-ui)
  and SWS.
- [Project and distribution management](docs/architecture/distro-model.md):
  Scarlet SDK's `cargo scarlet` configures projects and composes kernels,
  modules, applications, and reusable bundles into bootable images.
  See the [tooling guide](docs/build-system/README.md).
- [Kernel services](docs/kernel/README.md): shared filesystems and namespaces,
  [networking](docs/network/architecture.md), and static or
  [loadable modules](docs/modules/lsm.md).
- [Device and media support](docs/README.md#kernel-and-device-subsystems):
  VirtIO, display presentation, audio, and video decode, with
  [codec options](user/video_player/README.md) selected by applications and bundles.
- AArch64 and RISC-V 64, with [QEMU images](#quick-start). The
  [x86-64 port](projects/x86_64-limine-desktop/README.md) runs the desktop, but
  not Linux programs.

## Desktop

| Virtual desktops | Application launcher |
| :---: | :---: |
| [<img src="docs/assets/screenshots/scarlet-virtual-desktops.png" alt="Scarlet workspace overview with virtual desktop thumbnails and open application windows" width="440">](docs/assets/screenshots/scarlet-virtual-desktops.png) | [<img src="docs/assets/screenshots/scarlet-launcher.png" alt="Scarlet application launcher with a search field and application grid" width="440">](docs/assets/screenshots/scarlet-launcher.png) |
| The workspace overview shows virtual desktops and their open windows. | Open installed desktop applications from the launcher. |

## Hardware Support

Alongside the in-tree QEMU images, Scarlet has experimental support for real
hardware through standalone projects:

- [Apple Silicon](https://github.com/petitstrawberry/scarlet-project-applesilicon):
  Apple-specific BSP, drivers, and deployment tooling.
- [Qualcomm SC7180 Chromebook](https://github.com/petitstrawberry/scarlet-project-chromebook):
  Google CoachZ rev3 (Trogdor) board integration.
- [Nintendo Switch](https://github.com/petitstrawberry/scarlet-project-switch):
  Erista / Tegra210 board integration, booted through Hekate.

See each project for supported models, device coverage, and build/deployment
instructions.

## Quick Start

All it takes is Nix. Clone the repository, make a disk once, and boot the
AArch64 full image in QEMU:

```bash
git clone https://github.com/petitstrawberry/Scarlet.git
cd Scarlet

# Make a disk once, then boot with it. The disk keeps the guest's writes
# across runs.
nix run .#new-rootfs-aarch64-full
nix run .#run-aarch64-limine-full
```

AArch64 is the recommended starting point, with more runtime validation at
present. RISC-V 64 and the other projects are run from the Nix development
shell; see the [development guide](docs/development/README.md).

This follows the `dev` branch. The latest release, **Scarlet 1.0.1 "Akane"**,
is the `distro-v1.0.1` tag; it predates much of what is described above.

On desktop hosts, full images open a GL-enabled QEMU window automatically
(Cocoa with Retina on macOS; GTK or SDL on Linux). By default the CPU runs on
HVF on Apple Silicon Macs and on TCG elsewhere, and serial logs remain in the
terminal. For KVM/HVF setup, headless/VNC options, builds, and development
commands, see the [development guide](docs/development/README.md).
For physical devices, follow the relevant [hardware project](#hardware-support).

## Documentation

The [documentation index](docs/README.md) maps subsystem designs, API references,
and compatibility details. Developer entry points:

- [Development guide](docs/development/README.md): environment,
  images, runners, tests, formatting, and Rustdoc.
- [Kernel development](docs/kernel/README.md): source map, boot, memory,
  filesystems, drivers, and modules.
- [Application development](docs/userspace/README.md): Rust std/no_std libraries,
  application builds, image integration, and services.
- [Project and distribution model](docs/architecture/distro-model.md): projects,
  BSPs, bundles, image layers, and dependency locks.

Development notes are on the author's blog, [Ichigo Notes](https://ichigo.dev/) (Japanese).

## Contributing

Contributions are welcome. Please keep changes scoped, run the relevant
`cargo make` tasks before sending a PR, and update docs when changing public
interfaces, project manifests, or user-visible behavior.

## License

This project is licensed under the MIT License. See [LICENSE](LICENSE).
