# Scarlet Desktop on iOS

This project packages the stock `bundles/desktop` distribution with the iOS
Minimum project's BSP and initramfs fixtures. Its images (`images.nix`, the
flake's `scarlet-image-aarch64-user-ios-desktop`) are built for the iOS
userspace ABI of `nix/abi.nix`, like Minimum's; other projects' programs in
the bundles are rebuilt from their sources for it.
Minimum remains the Base + CLI distribution. There is no separate Desktop BSP
or replacement guest desktop implementation.
Both filesystem copies of `/init` use the existing `ios-init-pie` feature so
the catalog never receives Base's fixed-address bootstrap executable.

From the repository root:

```sh
nix run .#ios-aarch64-user-ios-desktop -- image --release --locked
nix run .#ios-aarch64-user-ios-desktop -- run --release --locked -- --display --tablet
```

The app brings its own toolchain, so no development shell is needed. Inside
the development shell, `projects/aarch64-user-ios-desktop/tools/scarlet_ios.sh`
takes the same arguments.

The shared Apple BSP currently pins SGFX's WGPU backend at
`c373416e8dc3d86e7ff1bc397d6b5383aa093409`, which provides shared color-target
and sampled-image bindings. GitHub currently does not serve that revision.
The SDK's project-local Cargo Git cache needs the revision from a trusted
local SGFX checkout. Both Apple BSPs use this same pin.

iPhone and iPad report tablet posture by default. `--tablet` can also force it
when running the iOS app on other device idioms.
A hardware keyboard types into Desktop while its tab is selected. The app
sends each key's USB HID usage to Scarlet's `keyboard` input device. Scarlet
treats it as a built-in keyboard, so the soft keyboard still appears.
The runner installs on the booted Simulator. To package for a device, use
`image --target aarch64-apple-ios --release --locked` with the existing
`PROVISIONING_PROFILE` and `SIGNING_IDENTITY` settings. The default bundle ID is
`org.scarletos.ios.desktop`; `BUNDLE_ID` overrides it for provisioning.
Use a device provisioning profile that grants Extended Virtual Addressing
for Desktop. Individual signed guests reserve host virtual address windows.
The packager includes the entitlement when the selected profile grants it.
Desktop has a separate app container from Minimum, preserving its CLI disk.
Its disk holds the whole distribution. After an app update, the first boot
replaces the programs that the new app can no longer run, as Minimum's README
describes, and keeps accounts and other files.
Its Info.plist sets the boolean `ScarletDefaultDisplay` to `true` for the Swift
launch UI; Minimum defaults to `false`. The shared packager accepts
`SCARLET_IOS_DEFAULT_DISPLAY=1`, which Desktop's `tools/scarlet_ios.sh`
supplies. It also sets `SCARLET_IOS_DISPLAY_NAME="Scarlet Desktop"` for the Home
screen label; Minimum keeps `Scarlet`.
As with Minimum, an existing Desktop writable root is retained across installs.

The app and `iphonesimulator-release.app-path` live in this project's
`.scarlet/images/`. To run an already packaged app without rebuilding:

```sh
SCARLET_RELEASE=1 projects/aarch64-user-ios-desktop/tools/run_ios.sh --display --tablet
```

The rootfs contains the guest driver of the hosted systems at
`/lib/sgfx/libsgfx_hosted.so` and its unchanged `hosted.sgfx-driver`
descriptor (`gpu_backend=scarlet-hosted`), built for the iOS ABI. No macOS
host library is linked into the iOS app.

The flake's `scarlet-ios-inputs-aarch64-user-ios-desktop` scans both images
for Scarlet ELF objects; packaging converts each unique one to a signed
framework and lists it in `guest-images`. This includes the hosted DSO and the
stock Desktop's other libraries. The runtime's existing digest-based trusted
catalog resolves the guest DSO; packaging does not bypass its checks. The shared
iOS BSP supplies the hosted SGFX GPU endpoint and Metal presentation, using the
shared hosted backend. This project packages its stock guest-side driver and
Desktop distribution.

The stock Myrica browser, Myrica Vulkan probe and Kureha Code prebuilts remain
on disk but cannot execute on iOS: the first two are fixed-address ELF files,
and Kureha lacks 16 KiB load-segment alignment. These are the same prebuilt
exceptions in the earlier validated stock image. `ios-catalog-exclusions.json`
records their exact hashes and reasons; changed or missing files require review.
Every other catalog/AOT failure remains fatal. No executable framework is
registered for these three programs. Compatible upstream prebuilts are needed
before they can join the signed catalog.

The shared packaging script selects the project with `SCARLET_IOS_PROJECT`
and takes the Nix-built inputs from `SCARLET_IOS_INPUTS` when set. After
packaging, verify the app:

```sh
python3 projects/aarch64-user-ios-desktop/tools/verify_package.py
```

The verifier checks stock Desktop entrypoints, the hosted driver's place in
the hash-derived framework catalog, copied filesystem images and app
signatures. It does not assert GPU rendering or guest service startup.
