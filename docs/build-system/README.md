# Scarlet build system

Scarlet's kernels, userspace and images are built by Nix. The flake builds
each kernel with scarlet-sdk's `lib.mkKernel`, the userspace packages of this
repository with the Scarlet Rust toolchain of
[scarlet-rust-nix](https://github.com/petitstrawberry/scarlet-rust-nix), and
composes images with scarlet-sdk's `lib.mkImages`. Projects keep a
`scarlet.toml` manifest for their BSP, kernel features, modules and runner,
which `cargo-scarlet` from the separate
[scarlet-sdk repository](https://github.com/petitstrawberry/scarlet-sdk)
reads to build a kernel during development.

The SDK's own
[tooling contract](https://github.com/petitstrawberry/scarlet-sdk/blob/main/docs/1.0-contract.md)
defines its CLI, manifest and plugin boundary. The package versions, manifest
schema, Cargo locks, flake lock and kernel ABI are separate things.

Repository setup, build/run tasks, and emulator settings are covered separately
in the [development guide](../development/README.md).

## Quick start

From the repository root:

```sh
# A kernel, or a project's images.
nix build .#scarlet-kernel-aarch64-limine-full
nix build .#scarlet-image-aarch64-limine-minimal

# The AArch64 full and microvm projects: make a root filesystem disk once,
# then boot with it.
nix run .#new-rootfs-aarch64-full
nix run .#run-aarch64-limine-full
```

See [running the Nix-built image](../development/qemu.md#running-the-nix-built-image).
Each project's README lists its outputs. They are named after the project,
except a root filesystem that several projects boot, which is named after the
image:

| Output | Contents |
| --- | --- |
| `scarlet-kernel-<project>` | `kernel.elf` |
| `scarlet-image-<project>` | Every image of the project's `images.nix`, or the ones it lists |
| `scarlet-boot-<project>`, `scarlet-esp-<project>`, ... | One image of the project, for its runner |
| `scarlet-rootfs-<image>` | A root filesystem a new disk starts from, such as `scarlet-rootfs-aarch64-full` |
| `scarlet-userspace-<arch>` | Every userspace package some bundle or image of that architecture installs from |
| `bundles.<system>.<arch>.<name>` | The bundles as layer lists, for other projects' `lib.mkImages` images |

During kernel development, `cargo scarlet` builds the kernel of a project
from the [development environment](../development/README.md#development-environment):

```sh
# Kernel/BSP only.
cargo scarlet build --project projects/aarch64-limine-full

# Build the kernel, then launch the project runner on the images it finds.
cargo scarlet run --project projects/aarch64-limine-full --release
```

See [userspace development](../userspace/README.md) for application-only builds.

## Project layout

The tracked reference projects are
[AArch64 full](../../projects/aarch64-limine-full/scarlet.toml),
[AArch64 minimal](../../projects/aarch64-limine-minimal/README.md),
[RISC-V full](../../projects/riscv64-limine-full/README.md),
[AArch64 microvm](../../projects/aarch64-limine-microvm/README.md),
[AArch64 crosvm](../../projects/aarch64-limine-crosvm/README.md),
[x86-64 minimal](../../projects/x86_64-limine-minimal/README.md),
[x86-64 desktop](../../projects/x86_64-limine-desktop/README.md), and
[RV32GC SBI desktop](../../projects/riscv32-sbi-desktop/README.md). The
unikernel projects, which link one application with the kernel on QEMU virt,
are in [uni-scarlet](https://github.com/petitstrawberry/uni-scarlet). Their BSP is the application, and
[unikernel components](../kernel/unikernel.md) lists what such an image can
select. The hosted
projects ([Linux](../../projects/aarch64-user-linux-minimum/README.md),
[Scarlet minimum](../../projects/aarch64-user-scarlet-minimum/README.md),
[Scarlet desktop](../../projects/aarch64-user-scarlet-desktop/README.md),
[macOS](../../projects/aarch64-user-macos-full/README.md),
[iOS minimum](../../projects/aarch64-user-ios-minimum/README.md) and
[iOS desktop](../../projects/aarch64-user-ios-desktop/README.md)) build
host programs and their Scarlet userspace images.
Their layout is:

```text
projects/<project>/
  scarlet.toml                  # Project, BSP, modules, runner
  images.nix                    # The project's images and their layers
  bsp/
    Cargo.toml, Cargo.lock      # Executable BSP and its Rust dependencies
    build.rs, src/main.rs       # Link configuration and boot entry
    lds/                        # BSP linker scripts
    .cargo/config.toml          # Bare-metal kernel target/build-std
  tools/                        # Project runner and helpers
  .scarlet/
    scarlet-modules/            # Generated kernel/module aggregation crate
    images/                     # Images a runner boots when not given others
```

There are no separate tracked Apple Limine projects in this tree.
External BSP repositories and historical board investigations have their own
scope. Do not use their paths as checked-in reference project names.

## CLI

`cargo scarlet` builds a project's kernel and runs its runner. Images are not
composed by it here: the project manifests declare none.

| Command | Scope |
| --- | --- |
| `build --project <path>` | Generate module aggregation, build the BSP, attempt kernel-symbol sidecar injection |
| `check --project <path>` | Type-check the BSP and its dependencies |
| `clippy --project <path>` | Run Clippy for the BSP; trailing `-- ...` supplies child arguments |
| `run --project <path>` | Build the kernel and invoke `[runner].command`; trailing arguments go to the runner |
| `new --project <name>` | Scaffold an editable project; not a ready-made board port |
| `new --lsm <name>` | Scaffold a loadable Scarlet module |
| `build --lsm <path>` | Build a loadable module, instead of a project |

Project commands require `--project`; `build` does not default to the current
directory. The LSM alternatives use `--lsm`, not `--module`.

| Option | Applies to | Meaning |
| --- | --- | --- |
| `--release` | build, check, clippy, run | Select release profile |
| `--target <target>` | build, check, clippy, run | Override the build target; LSM builds require a target JSON path |
| `--no-image` | run | Skip image composition and invoke the runner |
| `--output <dir>` | LSM build | Copy the built module into this directory |

## Project manifest (schema 2)

Current reference projects use `[bsp]`. For example, the BSP/module portion
of a project under `projects/<name>/` is:

```toml
schema_version = 2

[project]
name = "my-scarlet-project"

[bsp]
path = "bsp"
package = "scarlet"

[bsp.kernel]
source = { path = "../../kernel" }
features = { network = true, user-fpu = true, user-vector = true, limine = true, hypervisor = false }

[modules]
"scarlet-module-prototype" = { path = "../../modules/scarlet-module-prototype", enabled = true }
```

`[bsp].path` is relative to the project. The BSP's `.cargo/config.toml`
must define `[build].target`. Bare-metal BSPs point to JSON files in
`kernel/targets/`. Hosted BSPs use host target triples. Kernel source paths are relative
to the project manifest. Kernel features can be a list of enabled names or
a table of boolean states. Explicit false states are checked against Cargo
feature unification.

The older `[kernel]` form remains accepted, with `package`, `source`,
`target`, `target_json`, and a boolean `features` table. It uses the project
root as the executable BSP root. It is distinct from the reference projects'
current `bsp/` layout.

Kernel sources accept paths or Git tables, for example:

```toml
[bsp.kernel]
source = { git = "https://github.com/petitstrawberry/Scarlet", branch = "dev" }
features = ["network", "limine"]
```

Kernel and static-module Git dependencies are rendered as Cargo dependencies
in `scarlet-modules`; the BSP's `Cargo.lock` resolves them. The Nix-built
kernel vendors that lock, so a change to it also updates the kernel's
`vendorHash` in `nix/packages.nix`.

### Static modules versus LSMs

Enabled `[modules]` entries are ordinary Rust library crates linked through
the generated `scarlet-modules` crate. Each exposes `force_link()`; the BSP
calls `scarlet_modules::force_link()` to retain module initialization.

Entries accept `path`, Cargo-like `git` with `rev`/`branch`/`tag`, or
`version`/`registry`, plus `features`, `default-features`, and `enabled`.
Disabled entries are omitted from aggregation. These are not `.lsm` files
and do not require an LSM scaffold. See the
[static prototype](../../modules/scarlet-module-prototype/src/lib.rs) and
[loadable module guide](../modules/lsm.md).

### Local overrides

`scarlet.local.toml` merges over `scarlet.toml` before typed parsing:

```toml
[bsp.kernel.features]
hypervisor = true
```

Tables merge recursively; arrays append; other values are replaced by the local
value, including a change of representation. This is not array deletion or a
second lock file. Keep local overrides outside version control.

## Bundles and images

What an image contains is described in Nix and composed by scarlet-sdk's
`lib.mkImages`:

```text
bundles/<name>/bundle.nix       # A bundle: the layers it installs
projects/<project>/images.nix   # A project's images and their layers
nix/crates.nix                  # Where each Cargo package of this repository lives
nix/userspace.nix               # How those packages and the app bundles are built
nix/bundles.nix                 # The scope `s` bundles and images are written in
```

A bundle is a function from the scope `s` to a list of layers. A layer says
what is installed where, never how it is built:

```nix
s:
[
  { kind = "copy"; source = s.here + "/fs"; to = "/"; }
  (s.bin "userprogram" "sh" "/bin/sh")
  (s.only [ "aarch64" ] (s.lib "sws-client-c" "sws_client_c" "/lib/libsws_client_c.so"))
  (s.published "sgfx/platforms/scarlet" "/")
  s.bundles.cli-utils
]
```

| In scope | Meaning |
| --- | --- |
| `s.here` | The directory of the file being written |
| `s.bin package name to`, `s.lib package name to` | A binary or shared library of a package of `nix/crates.nix` |
| `s.app recipe to` | The app bundle of an `app.toml` recipe of this repository |
| `s.published name to` | What another project publishes for Scarlet in its flake, by `<repo>/<path>` |
| `s.archive { url; sha256; format; to; }` | An archive; `{arch}` expands in `url` and `to`, and `sha256` may give one hash per architecture |
| `s.files.<name>` | A file from outside the repository, such as the CA bundle |
| `s.only arches layers` | The layers on those architectures only |
| `s.bundles.<name>` | Another bundle, in place |
| `s.arch`, `s.pkgs` | The architecture, and nixpkgs for files an image makes itself |

Layers apply in order and lists nest, so a later layer replaces what an
earlier one installed. `nix/crates.nix` lists no binaries: each package is
built once per architecture with every binary and library that some bundle or
image installs from it. Adding a program to an image is one `s.bin` line.
An entry may also set `package`, `features` and `defaultFeatures`, a build
`env`, the further repository `paths` a package outside `user/` builds from,
and settings for one architecture only under that architecture's name.

`projects/<project>/images.nix` is the same kind of function, returning the
images described below with those layers.

## Images

`projects/<project>/images.nix` is a function of the same scope `s`, returning
the project's images by name. `nix/packages.nix` lists the projects of each
architecture (`imageProjects`) and binds their images to outputs. An image
has a `format`, an `output` path, optional `deps`, and ordered `layers`; a
consuming image must declare its dependencies, and cycles and unknown
dependency names are errors.

```nix
s:
{
  initramfs = {
    format = "newc";
    output = "initramfs.cpio";
    layers = [ s.bundles.base s.bundles.cli-utils ];
  };
  boot = {
    format = "limine-uefi";
    output = "esp.img";
    cmdline = "console=ttyS0 root=/dev/vblk0p2 rootfstype=ext2";
    deps = [ "initramfs" ];
    layers = [ { kind = "image"; source = "initramfs"; to = "/boot/initramfs"; } ];
  };
}
```

| Format | Operation |
| --- | --- |
| `newc` | Compose a CPIO newc filesystem archive |
| `ext2` | Compose an ext2 filesystem image |
| `gpt-ext2` | Compose a single-ext2-partition GPT image |
| `gpt` | Combine declared partition payload images |
| `limine-uefi` | Make a FAT ESP with Limine, the kernel and the image's layers |

The layers `lib.mkImages` composes are `copy` (a store path), `archive` (a
SHA-256-pinned archive, unpacked while composing so it keeps its owners,
modes and device nodes) and `image` (another image of the project, such as
the initramfs in a boot image). What the scope helpers return is one of
these: `s.bin`, `s.lib`, `s.app` and `s.published` copy what Nix built.
Layers are applied in order, and a later layer may replace earlier files.
Full boot/rootfs recipes are in the reference projects' `images.nix`, not an
implicit global SDK image; see [Limine boot](../boot/limine.md).

## Locks and reproducibility

Every input is pinned by Nix:

- `flake.lock` pins scarlet-sdk, the Scarlet Rust toolchain, nixpkgs and the
  projects whose published builds the bundles install.
- Each userspace Cargo lock is vendored with the hash in
  `nix/userspace-hashes.nix`, and each kernel's BSP lock with the
  `vendorHash` of its output in `nix/packages.nix`.
- Archives and other downloads carry their SHA-256 in the layer or the
  derivation that fetches them.

Images are reproducible: building the same revision gives the same bytes.
Only the files a derivation reads are its source, so editing a project's
`images.nix` rebuilds its images but not its kernel, and editing a runner
under `tools/` rebuilds nothing.

## Runners

`limine-uefi` images are made by scarlet-sdk's Limine plugin, which
`lib.mkImages` runs; the flake supplies Limine's UEFI loader for each
architecture.

`[runner].command` runs from the project directory. Release runs set
`SCARLET_RELEASE=1`, and trailing CLI arguments go to the runner. The runner
owns emulator/device configuration and is not sandboxed. The flake's
`run-<project>` apps run the same scripts with the Nix-built images.

## Generated files and scaffolding

Aggregation `Cargo.toml` / `src/lib.rs` under `.scarlet/` are SDK-owned
artifacts. Do not manually patch generated
dependencies; change source manifests instead. Aggregation
`.cargo/config.toml` is initialized only when missing, so existing
project-specific configuration is retained.

```sh
cargo scarlet new --project my-board --target aarch64-unknown-none-elf --kernel-path kernel
cargo scarlet new --lsm my-module --kernel-path kernel
```

Run these from a checkout with the indicated kernel path, using new destination
names. The current project scaffold uses the legacy project-root BSP layout:
`Cargo.toml`, `build.rs`, `src/main.rs`, `lds/`, `.cargo/config.toml`,
`scarlet.toml`, and `.scarlet/scarlet-modules/`. It does not clone a reference
board or create the modern reference projects' `bsp/` subdirectory.

After scaffolding, configure actual target JSON paths (including the `.json`
suffix), linker scripts, build-std, boot entry, and runner, and describe the
project's images in an `images.nix`. The emitted
boot entry is a placeholder. For a current Limine project, use the tracked
reference BSPs as the implementation guide. LSM scaffolding instead emits
`module.toml`, `src/lib.rs`, and its Cargo/build configuration.

## See also

- [Repository development](../development/README.md)
- [Kernel development](../kernel/README.md)
- [Userspace development](../userspace/README.md)
- [Distribution model](../architecture/distro-model.md)
- [LSM](../modules/lsm.md)

See [native applications](applications.md) for app recipes, app image layers, catalog reload and the native filesystem layout.
