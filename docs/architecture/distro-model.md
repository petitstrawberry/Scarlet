# Scarlet Distribution Model

This records the project-centric direction from issue #461, reconciled with
the current layout on 2026-09-06. It supersedes the earlier BSP/Image/Distro
split proposal. For executable CLI/layer details, use the
[build-system guide](../build-system/README.md).

Scarlet is treated as the official reference distribution of the Scarlet OS
platform. This repository keeps the known-good composition of kernel, modules,
bundles, userland, image recipes, boot configuration, and run workflows. Its
flake builds all of them with Nix; the build and image tooling lives in
`scarlet-sdk`, as `cargo scarlet` and the Nix functions `lib.mkKernel` and
`lib.mkImages`.

## Current Direction

The model is project-centric:

- A project is the buildable Scarlet target and local BSP boundary.
- `scarlet.toml` is the project manifest for its BSP, kernel features,
  modules, and runner; `schema_version = 2` is the active schema.
- `images.nix` describes the project's images, composed from ordered layers.
- Bundles (`bundle.nix`) are reusable ordered layer collections.
- `flake.lock` pins every external input; Cargo locks are vendored with
  recorded hashes.
- `scarlet.local.toml` is a gitignored per-developer override file.

The earlier `scarlet-config.toml`, `bsp.toml`, `kernel.toml`, standalone
`image.toml`, and Yocto-style `machines/`, `distros/`, `recipes/`, and
`packagegroups/` directories are no longer the target model.

## Repository Roles

```text
petitstrawberry/Scarlet
  Official reference distribution and integration repository.
  Contains kernel source today, in-tree userland, bundles, projects, and locks.

petitstrawberry/scarlet-sdk
  Build, check, clippy, scaffold, and run tooling, and the Nix functions that
  build kernels and compose images. Provides cargo-scarlet and image plugins
  through the development environment.

petitstrawberry/scarlet-ui, petitstrawberry/sgfx and the application projects
  Separate sources, consumed through Cargo and through what their flakes
  publish for Scarlet.

Possible future splits
  Kernel, core utilities, other libraries, apps, drivers, and modules can
  become independent sources where their boundaries justify it.
```

This keeps the convenient clone-and-run workflow while every source, local or
external, is pinned by the flake.

## Terms

| Term | Meaning |
|---|---|
| Project | A directory with `scarlet.toml`, a selected BSP, `images.nix`, a runner, generated `.scarlet/`, and optional project-local files. |
| Project variant | A named project such as `aarch64-limine-full`, `riscv64-limine-full`, or `aarch64-limine-microvm`. |
| BSP boundary | The executable Cargo package selected by `[bsp].path` (currently `bsp/`), with target, boot entry and linker scripts; image and runner policy remains in the project. |
| Distro shape | The selected ordered layer composition for initramfs/rootfs/boot in a project's `images.nix`. |
| Layer | One ordered composition operation: `copy`, `archive`, or `image`. |
| Bundle | A `bundle.nix`: a reusable, ordered list of layers. |
| Boot image format | The packaging boundary: built-in filesystem/GPT formats or `limine-uefi` through the matching Limine plugin. |
| Lock file | `flake.lock`, pinning the flake's inputs, with the vendor hashes of the Cargo locks. |

`microvm` is not a QEMU machine name in this model. It is a project/distro
variant that happens to run on QEMU `virt` with virtualization enabled by the
project runner.

`limine-uefi` is not a distro by itself. It is a boot image format and plugin
boundary. A project may still be named `*-limine-*` when Limine is part of the
observable target identity.

## Current Layout

```text
Scarlet/
  kernel/
  user/
    bin/
    lib/
    std-bin/
  modules/
  drivers/
  bundles/
    base/
      bundle.nix
      fs/
    cli-utils/
      bundle.nix
    desktop/
      bundle.nix
      fs/
    experimental/
      bundle.nix
    buildroot/
      bundle.nix
      tools/
    debian/
      bundle.nix
      fs/
    rust-toolchain/
      bundle.nix
      fs/
    full/
      bundle.nix
    full-buildroot/
      bundle.nix
    ...
  projects/
    aarch64-limine-full/
      scarlet.toml
      images.nix
      bsp/
        Cargo.toml
        Cargo.lock
        .cargo/config.toml
        build.rs
        src/main.rs
        lds/
      tools/
      .scarlet/
    aarch64-limine-minimal/
    riscv64-limine-full/
    aarch64-limine-microvm/
    x86_64-limine-desktop/
    ...
  nix/
  docs/
  flake.nix
  flake.lock
```

There is intentionally no in-repository `cargo-scarlet/` implementation
directory in the current layout. The CLI is supplied by `scarlet-sdk`.

## Manifest Schema

Every active project manifest uses schema version 2. It names the BSP, the
kernel's features, the static modules, and the runner:

```toml
schema_version = 2

[project]
name = "scarlet-aarch64-limine-microvm"

[bsp]
path = "bsp"
package = "scarlet"

[bsp.kernel]
source = { path = "../../kernel" }
features = ["network", "user-fpu", "user-vector", "hypervisor", "limine"]

[modules]
"scarlet-module-prototype" = { path = "../../modules/scarlet-module-prototype", enabled = false }

[runner]
command = "tools/run_aarch64.sh"
```

## Images

A project's `images.nix` returns its images by name. This is the microvm
project's initramfs and boot image:

```nix
s:
{
  initramfs = {
    format = "newc";
    output = ".scarlet/images/initramfs-aarch64-microvm.cpio";
    layers = [
      s.bundles.sgfx-native
      s.bundles.base
      (s.bin "userprogram" "microvm-init" "/init")
    ];
  };
  boot = {
    format = "limine-uefi";
    output = ".scarlet/images/limine-aarch64-microvm.img";
    cmdline = "console=ttyAMA0 root=/dev/vblk0 rootfstype=ext2 rootwait";
    deps = [ "initramfs" ];
    layers = [ { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; } ];
  };
}
```

Layers are applied in declaration order. Later layers can overwrite files from
earlier layers, and lists of layers nest.

| Kind | Purpose |
|---|---|
| `copy` | Copy a file or directory, built or fetched by Nix, into the image. |
| `archive` | Verify a SHA-256-pinned archive and extract it into the image. |
| `image` | Include another image output, such as initramfs in a boot image. |

The scope `s` turns what a bundle names into these layers: a binary of a
package of this repository (`s.bin`), an app recipe (`s.app`), or what another
project publishes in its flake (`s.published`). Paths are relative to the file
where they appear (`s.here`), so bundles and projects remain relocatable. See
[bundles and images](../build-system/README.md#bundles-and-images).

## Bundles

Bundles are the scalable replacement for hardcoded image package groups. They
contain ordered layers, not packages:

```nix
# bundles/base/bundle.nix (excerpt)
s:
[
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }
  (s.bin "userprogram" "sh" "/bin/sh")
]
```

Images and other bundles include them in place:

```nix
layers = [ s.bundles.full ];
```

The current reference distro uses these bundle roles:

| Bundle | Role |
|---|---|
| `base` | Minimal system files, core Scarlet services/commands, and the native ELF64 interpreter on supported architectures. |
| `cli-utils` | Common command-line utilities. |
| `desktop` | Native SGFX preparation/drivers, desktop shell, UI demos, media, input, and desktop support files. |
| `buildroot` | Buildroot Linux userspace for AArch64 and RISC-V 64. |
| `debian` | Pinned Debian Linux userspace and compatibility overlays (currently AArch64 only). |
| `experimental` | External or experimental apps. |
| `rust-toolchain` | Published Scarlet-native rustc, target libraries, codegen backend, and linkers. |
| `full` | Composes desktop, Debian, experimental, and Rust toolchain layers. |
| `full-buildroot` | Composes desktop, Buildroot, experimental, and Rust toolchain layers for AArch64 and RISC-V 64. |

The flake also publishes the bundles as layer lists (`bundles.<system>.<arch>`)
for other projects' images.

## Locking

`flake.lock` pins scarlet-sdk, the Rust toolchain, nixpkgs, and every project
whose published builds the bundles install; `nix flake lock` updates it.
Cargo locks are vendored with the hashes recorded in
`nix/userspace-hashes.nix` and, for kernels, `nix/packages.nix`. Archives and
downloads carry their SHA-256. Building a revision twice gives the same image
bytes.

## CLI

Images and kernels are flake outputs:

```sh
nix build .#scarlet-kernel-aarch64-limine-full
nix build .#scarlet-image-aarch64-limine-minimal
nix run .#new-rootfs-aarch64-full
nix run .#run-aarch64-limine-full
```

`cargo scarlet` remains the kernel developer's frontend:

```sh
cargo scarlet build --project projects/aarch64-limine-full
cargo scarlet check --project projects/aarch64-limine-full
cargo scarlet clippy --project projects/aarch64-limine-full
cargo scarlet run --project projects/aarch64-limine-full --release
cargo scarlet new --project my-board --target aarch64-unknown-none-elf
cargo scarlet new --lsm my-module
```

The standalone `scarlet` CLI can still be added later.

## Build And Run Flow

```text
nix run .#run-aarch64-limine-microvm
  -> build the kernel from the project's BSP and scarlet.toml (lib.mkKernel)
  -> build the userspace packages the images install
  -> compose the initramfs and the Limine boot image (lib.mkImages)
  -> invoke the project runner with the boot image and the root disk
```

For Limine projects, the boot image is built by the Limine plugin. The runner
then launches QEMU with the project-specific device and machine flags.

## Migration Status

Completed or effectively in place:

- [x] `Scarlet` acts as the official reference distro/integration repository.
- [x] `scarlet-sdk` supplies `cargo-scarlet` through the development
  environment.
- [x] Project manifests use `schema_version = 2`.
- [x] `scarlet-config.toml` has been removed from active projects.
- [x] Image composition is ordered layers, described in Nix.
- [x] Reusable bundles exist under `bundles/`.
- [x] In-tree apps can be included or excluded by image layer selection.
- [x] External applications are included from what their flakes publish.
- [x] Every project's kernel and images are built by Nix, pinned by
  `flake.lock`.
- [x] AArch64 microvm is run by `nix run .#run-aarch64-limine-microvm`.

Remaining work:

- [x] Update the issue body and architecture document so they supersede the old
  BSP/Image/Distro proposal preserved in historical comments.
- [ ] Decide how much of `user/bin` should remain a multi-binary package versus
  moving stable utilities into split packages/repositories.
- [ ] Move kernel, core utilities, libraries, drivers, modules, and apps to
  external repositories only when their interfaces are stable enough.
- [ ] Keep `scarlet.local.toml` consistently ignored and documented.
- [x] Remove stale scripts or docs that assume an in-tree `cargo-scarlet/`
  implementation directory.
- [ ] Add a standalone `scarlet` CLI only if platform/workspace operations grow
  beyond what fits naturally in `cargo scarlet`.

## Non-Goals

- Do not reintroduce Yocto-style metadata directories as the primary model.
- Do not make `microvm` a machine abstraction just because QEMU is used.
- Do not make Limine a distro abstraction; it is a boot image format boundary.
- Do not require a physical repository split before project manifests and
  bundles are stable.
- Do not use git submodules as the primary composition mechanism.
