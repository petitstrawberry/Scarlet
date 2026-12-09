# Scarlet Minimum on iOS

Scarlet Minimum runs the Base and CLI Utilities bundles in an iOS app. It
boots to a guest console. For the graphical session and bundled desktop apps,
use [Scarlet Desktop on iOS](../aarch64-user-ios-desktop/README.md).

## Run in Simulator

Use an Apple silicon Mac with Xcode and an iOS Simulator runtime. Boot a
Simulator, then from the repository root:

```sh
nix run .#ios-aarch64-user-ios-minimum -- run --release --locked
```

The app brings its own toolchain, so no development shell is needed. Inside
the development shell, `projects/aarch64-user-ios-minimum/tools/scarlet_ios.sh`
takes the same arguments.

The runner builds the BSP with Xcode, packages the app with the images Nix
builds, and installs and launches `org.scarletos.ios`. Tap the console
to focus input. Sign in as `root` with an empty password on a fresh Minimum
disk. The console's Ctrl button applies to the next character.

To build without launching, use `image --release --locked` in place of
`run --release --locked`. The project writes the app and an app path file
under `.scarlet/images/`. First launch copies the bundled ext2 image
to Application Support as `scarlet-root.ext2`. Later launches and app updates
reuse that writable disk. The first boot after an app update brings the disk
up to date with the new bundled image. It replaces each ELF file that is no
longer in the app's catalog with the bundled file at the same path, and adds
bundled paths that the disk lacks. Other files that are already on the disk
stay as they are, including configuration and accounts. The disk records the
bundled image it last matched in `/.scarlet-seed`, so later boots skip this.

## Install on an iPhone or iPad

Pair the device with Xcode, enable Developer Mode, and unlock it during
installation. Use an Apple Development identity and a provisioning profile
that includes the device and covers `org.scarletos.ios`. [Apple's device setup
guide](https://developer.apple.com/documentation/xcode/running-your-app-on-simulated-or-physical-devices)

Set `device` to the identifier printed by `xcrun devicectl list devices`. Run
these commands from the repository root in the development shell, or replace
`"$project/tools/scarlet_ios.sh"` with `nix run .#ios-aarch64-user-ios-minimum --`.

```sh
project=projects/aarch64-user-ios-minimum
export PROVISIONING_PROFILE=/path/to/profile.mobileprovision
export SIGNING_IDENTITY='Apple Development: Name (TEAMID)'
"$project/tools/scarlet_ios.sh" image --target aarch64-apple-ios --release --locked

app=$(cat "$project/.scarlet/images/iphoneos-release.app-path")
env -u DEVELOPER_DIR -u SDKROOT /usr/bin/xcrun devicectl device install app --device "$device" "$app"
env -u DEVELOPER_DIR -u SDKROOT /usr/bin/xcrun devicectl device process launch \
  --device "$device" --console org.scarletos.ios
```

Use the same bundle identifier for packaging, provisioning, and launch if
you set `BUNDLE_ID`.

## Smoke tests

Build and install the Simulator app first. Use a disposable Simulator for
`--boot-check`, which writes a marker to the guest disk.

| Launch argument | Checks | Expected result |
| --- | --- | --- |
| `--boot-check` | Guest boot, signed shared-library loading, and a disk marker read on the next boot | `SCARLET_BOOT_PASS` |
| `--scheduler-check` | Guest scheduling, signed exec, process groups, and heap growth and shrinkage | `SCARLET_AOT_PASS` |

```sh
SCARLET_RELEASE=1 projects/aarch64-user-ios-minimum/tools/run_ios.sh --scheduler-check
```

`tools/test_runtime_link.py` exercises dependency selection, `dlopen`, and
catalog rejection in a separate Simulator app. Pass the path from
`iphonesimulator-release.app-path`.

## How the guest runs

`scarlet.toml` defines the BSP; `images.nix` defines the initramfs and ext2
image, which the flake builds as `scarlet-image-aarch64-user-ios-minimum`.
The guest code in them is built for the iOS userspace ABI of `nix/abi.nix`: it
reserves x18, is position-independent, and keeps each loadable segment on its
own 16 KiB pages. Other projects' programs are rebuilt from their sources for
it, and prebuilt archives are installed unchanged.

`scarlet-ios-inputs-aarch64-user-ios-minimum` holds what the app packages
besides the BSP: both images, the scheduler fixture, and each Scarlet ELF of
the images that the app signs, with their catalog. `tools/scarlet_ios.sh`
builds the BSP, then `tools/build_app.sh` converts those ELF files to signed
frameworks. To package other inputs, set `SCARLET_IOS_INPUTS` to their
directory. At exec or library load, Scarlet looks up the guest file by content
hash in the app's catalog. Install an updated app package to run guest
binaries that introduce new hashes. The packager also writes the root image's
SHA-256 to `root.ext2.sha256`, which identifies the image for that update.
