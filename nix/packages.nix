# Nix-built Scarlet images. Each image is composed by `cargo scarlet compose`
# from separately built derivations: the kernel (scarlet-sdk lib.mkKernel),
# userspace (userspace.nix, as bundles.nix lays it out) and boot assets. The kernel does not
# depend on userspace, so userspace edits leave it cached.
{
  pkgs,
  scarlet-sdk,
  # scarlet-rust-nix: the Rust toolchain and its Cargo builders.
  rustNix,
  # Dev shell environment that userspace build scripts read.
  buildEnv,
  # Flakes of the other projects whose Scarlet artifacts the images use.
  projects,
}:
let
  inherit (pkgs) lib;
  inherit (pkgs.stdenv.hostPlatform) system;
  sdk = scarlet-sdk.packages.${system}.cargo-scarlet;
  abis = import ./abi.nix {
    inherit pkgs;
    rustNix = rustNix;
  };
  toolchain = rustNix.packages.${system}.scarlet-rust-toolchain;
  root = ../.;
  source = paths: lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions (map (path: root + path) paths);
  };
  # A project without its run scripts (tools/), which the kernel and image
  # builds do not read, so editing how a project is run rebuilds nothing.
  projectFiles =
    project:
    lib.fileset.difference (root + "/projects/${project}") (
      lib.fileset.maybeMissing (root + "/projects/${project}/tools")
    );
  # Without its image definitions as well, which only the images read, so
  # editing an image leaves the kernel cached.
  sourceWithProject = project: paths: lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions (
      [
        (lib.fileset.difference (projectFiles project) (
          lib.fileset.maybeMissing (root + "/projects/${project}/images.nix")
        ))
      ]
      ++ map (path: root + path) paths
    );
  };

  limine = rec {
    version = "12.4.0";
    binary = pkgs.fetchurl {
      url = "https://github.com/Limine-Bootloader/Limine/releases/download/v${version}/limine-binary.tar.gz";
      hash = "sha256-GeDxB/Avgh4c5qpLfIf23ytDUavCpkbMDVqt/RMqg9k=";
    };
    efi = file: pkgs.runCommand "limine-${version}-${file}" { } ''
      tar -xzf ${binary} --strip-components=1 --wildcards '*/${file}'
      cp ${file} $out
    '';
    bios = pkgs.runCommand "limine-${version}-bios" { } ''
      mkdir $out
      tar -xzf ${binary} -C $out --strip-components=1 --wildcards \
        '*/limine-bios.sys' '*/limine-bios-cd.bin'
    '';
  };
  # Limine's UEFI loader of each architecture it boots.
  limineLoader = {
    aarch64 = "BOOTAA64.EFI";
    riscv64 = "BOOTRISCV64.EFI";
    x86_64 = "BOOTX64.EFI";
  };

  # The devices of the hosted BSPs, with every crate they name by path: Cargo
  # reads the manifests of those for other hosts too.
  hostedDevices = [
    "/projects/shared/hosted"
    "/user/lib/scarlet-abi"
    "/user/lib/scarlet-os"
    "/user/lib/scarlet-rt"
    "/user/lib/std"
    "/user/lib/sws-client"
    "/user/lib/sws-protocol"
  ];

  kernel =
    {
      project,
      target,
      vendorHash,
      # A hosted BSP is a host program: it builds for the host's own triple
      # rather than a Scarlet target specification.
      hosted ? false,
      # Further sources the BSP depends on by path.
      paths ? [ ],
      # The target specification, as a path in the source tree: the kernel's
      # target of that name, unless the BSP has its own.
      targetFile ? "/kernel/targets/${target}.json",
      # For a macOS host program: entitlements to sign kernel.elf with
      # (ad-hoc), such as the hypervisor's.
      entitlements ? null,
    }:
    let
      src = sourceWithProject project (
        [
          "/kernel"
          "/modules"
          # Userspace crates the kernel and its hosted runtime depend on.
          "/user/lib/scarlet-abi"
          "/user/lib/scarlet-dhcp"
          "/user/lib/scarlet-loader-core"
          "/user/lib/scarlet-sys"
        ]
        ++ paths
      );
      vendor = rustNix.lib.vendorCargoDeps {
        inherit pkgs;
        name = "scarlet-kernel-${project}";
        lockFile = "${src}/projects/${project}/bsp/Cargo.lock";
        hash = vendorHash;
      };
      built = scarlet-sdk.lib.mkKernel {
        inherit pkgs sdk toolchain;
        name = "scarlet-kernel-${project}";
        project = "${src}/projects/${project}";
        target = if hosted then target else "${src}${targetFile}";
        cargoConfig = "${vendor}/.cargo/config.toml";
        cargoLock = "${src}/projects/${project}/bsp/Cargo.lock";
      };
    in
    # A macOS host program links against the system libraries of the SDK,
    # which also tells rustc where it is.
    let
      linked =
        if hosted && pkgs.stdenv.hostPlatform.isDarwin then
          built.overrideAttrs (prev: {
            buildInputs = (prev.buildInputs or [ ]) ++ [
              pkgs.apple-sdk
              pkgs.libiconv
            ];
          })
        else
          built;
    in
    if entitlements == null then
      linked
    else
      pkgs.runCommand "scarlet-kernel-${project}-signed"
        {
          nativeBuildInputs = [
            pkgs.cctools # codesign_allocate, for sigtool's codesign
            pkgs.darwin.sigtool
          ];
        }
        ''
          cp -R ${linked} $out
          chmod -R u+w $out
          codesign -f -s - --entitlements ${entitlements} $out/kernel.elf
        '';

  # What other projects publish for Scarlet in their flakes, by
  # `<repo>/<path>`. With a userspace ABI of nix/abi.nix, the projects' own
  # recipes build them again from their sources with that ABI.
  published =
    arch: abi:
    let
      flakes = if abi == null then projects else lib.mapAttrs (_: abi.rebuildFlake) projects;
      sgfx = flakes.sgfx.packages.${system};
      ui = flakes.scarlet-ui.packages.${system};
      vulkan = flakes.vulkan-loader.packages.${system};
      # A project's `scarlet-<arch>` output bound to identities, each at a path
      # inside it ("" for the whole tree), where the project publishes one.
      app =
        project: paths:
        let
          packages = flakes.${project}.packages.${system} or { };
          out = packages."scarlet-${arch}";
        in
        lib.optionalAttrs (packages ? "scarlet-${arch}") (
          lib.mapAttrs (_: path: if path == "" then out else "${out}/${path}") paths
        );
    in
    lib.optionalAttrs (sgfx ? "scarlet-${arch}") {
      "sgfx/platforms/scarlet" = sgfx."scarlet-${arch}";
    }
    // lib.optionalAttrs (sgfx ? "scarlet-${arch}-vulkan") {
      "sgfx/libvulkan_sgfx.so" = "${sgfx."scarlet-${arch}-vulkan"}/lib/libvulkan_sgfx.so";
    }
    // lib.optionalAttrs (ui ? "scarlet-${arch}-window") {
      "scarlet-ui/libscarlet_ui_window.so" = "${ui."scarlet-${arch}-window"}/lib/libscarlet_ui_window.so";
    }
    // lib.optionalAttrs (ui ? "scarlet-${arch}-widget-factory") {
      "scarlet-ui/examples/widget-factory/scarlet-ui-widget-factory" = "${ui."scarlet-${arch}-widget-factory"}/bin/scarlet-ui-widget-factory";
    }
    // lib.optionalAttrs (ui ? "scarlet-${arch}-orbit") {
      "scarlet-ui/examples/orbit/scarlet-ui-orbit" = "${ui."scarlet-${arch}-orbit"}/bin/scarlet-ui-orbit";
    }
    // lib.optionalAttrs (vulkan ? "scarlet-${arch}") {
      "Vulkan-Loader/native" = vulkan."scarlet-${arch}";
    }
    // app "carmine" { "carmine/carmine" = "bin/carmine"; }
    // app "boxcraft" { "boxcraft/boxcraft" = "bin/boxcraft"; }
    // app "vellum" { "vellum/vellum" = "bin/vellum"; }
    // app "cadence" { "cadence/platforms/scarlet" = ""; }
    // app "resonara" { "resonara/platforms/scarlet" = ""; }
    // app "moonlight-scarlet" { "moonlight-scarlet/moonlight" = "bin/moonlight"; }
    // app "yt-for-scarlet" {
      "yt-for-scarlet/yt" = "bin/yt";
      "yt-for-scarlet/yt-gui" = "bin/yt-gui";
    }
    // app "blitz" { "blitz/apps/scarlet-browser/blitz" = "bin/blitz"; }
    // app "easyrpg-player-scarlet" { "easyrpg-player-scarlet" = ""; }
    // app "scarlet-bundle-linux-games" {
      "scarlet-bundle-linux-games/bundles/openttd" = "";
    };

  # Projects whose images are built for each architecture.
  imageProjects = {
    aarch64 = [
      "aarch64-limine-minimal"
      "aarch64-limine-full"
      "aarch64-user-linux-minimum"
      "aarch64-user-macos-full"
      "aarch64-limine-microvm"
      "aarch64-limine-crosvm"
    ];
    riscv64 = [
      "riscv64-limine-full"
    ];
    riscv32 = [ "riscv32-sbi-desktop" ];
    x86_64 = [ "x86_64-limine-desktop" ];
  };

  # The bundles and project images of one architecture. `external` replaces or
  # adds to what other projects publish, e.g. a local build while developing.
  layout = arch: external: layoutWith { inherit arch external; };
  # The same for a userspace ABI of nix/abi.nix (null for the target's own),
  # the projects whose images use it and the further files they install.
  layoutWith =
    {
      arch,
      external ? { },
      abi ? null,
      projects ? imageProjects.${arch} or [ ],
      files ? { },
    }:
    import ./bundles.nix {
      inherit pkgs root arch projects;
      files = {
        # The manifest of `sgfx-hosted`, the guest half of the hosted SGFX driver.
        hostedSgfxDriver = root + "/projects/shared/hosted/sgfx/driver/hosted.sgfx-driver";
      }
      // files;
      published = published arch abi // external;
      src = lib.fileset.toSource {
        inherit root;
        fileset = lib.fileset.unions (
          [
            (root + "/bundles")
            (root + "/user/lib/scarlet-vulkan")
          ]
          ++ map projectFiles projects
        );
      };
      userspace =
        wanted:
        import ./userspace.nix {
          inherit pkgs sdk rustNix arch buildEnv wanted abi;
          src = source [
            "/.cargo"
            "/user"
          ];
          sourceWith = paths: source ([ "/.cargo" "/user" ] ++ paths);
        };
    };

  # The macOS container host runs its guests as hosted iOS does: x18 is the
  # platform's and pages are 16 KiB. Built with the iOS ABI, its programs
  # never use x18, which the macOS runtime would otherwise trap into and
  # rewrite at every entry to such code (memcpy, sha256, inflate, TLS).
  containersLayout = layoutWith {
    arch = "aarch64";
    abi = abis.ios;
    projects = [ "aarch64-user-macos-containers" ];
  };

  # The iOS projects: their images use the iOS ABI and install the boot
  # fixtures. Desktop's images take files from Minimum.
  ios = rec {
    projects = [
      "aarch64-user-ios-minimum"
      "aarch64-user-ios-desktop"
    ];
    layout = layoutWith {
      arch = "aarch64";
      abi = abis.ios;
      inherit projects;
      files = {
        inherit fixtures;
      };
    };

    # Freestanding ELF fixtures from Minimum's BSP tests: the boot checks in
    # the initramfs and the scheduler check the app carries.
    fixtures =
      let
        tests = "/projects/aarch64-user-ios-minimum/bsp/tests";
        src = source (map (file: "${tests}/${file}.S") [ "boot_library" "boot_fixture" "scheduler_fixture" ]);
        llvm = pkgs.llvmPackages_21;
      in
      pkgs.runCommand "scarlet-ios-fixtures"
        {
          nativeBuildInputs = [
            llvm.clang-unwrapped
            llvm.lld
          ];
        }
        ''
          tests=${src}${tests}
          set -- -z max-page-size=16384 -z separate-loadable-segments
          mkdir -p $out/lib $out/bin
          assemble() { clang -target aarch64-none-elf "$@"; }
          assemble -c $tests/boot_library.S -o library.o
          assemble -DSCARLET_ALTERNATE_LIBRARY -c $tests/boot_library.S -o library-alt.o
          ld.lld -shared "$@" -soname libboot-check.so library.o -o $out/lib/libboot-check.so
          ld.lld -shared "$@" -soname libboot-check.so library-alt.o -o $out/lib/libboot-check-alt.so
          assemble -c $tests/boot_fixture.S -o boot.o
          ld.lld -pie "$@" --dynamic-linker=/bin/scarlet-ld -e _scarlet_boot_start \
            --export-dynamic --unresolved-symbols=ignore-all \
            boot.o $out/lib/libboot-check.so -o $out/bin/boot-check
          assemble -c $tests/scheduler_fixture.S -o scheduler.o
          ld.lld -pie --no-dynamic-linker "$@" -e _scarlet_scheduler_start scheduler.o -o $out/scheduler.elf
          # Mark each ELF with Scarlet's OS ABI.
          for elf in $out/lib/libboot-check.so $out/lib/libboot-check-alt.so $out/bin/boot-check $out/scheduler.elf; do
            printf '\123' | dd of=$elf bs=1 seek=7 conv=notrunc 2>/dev/null
          done
        '';

    # What the iOS app packages besides the BSP, from one project's images:
    # the images as initramfs.cpio and root.ext2, the scheduler fixture, and
    # every Scarlet ELF in them that the app signs, by content hash, with
    # its catalog. The app is built on the host with Xcode
    # (tools/build_app.sh).
    inputs =
      project:
      let
        images = image {
          inherit project layout;
          arch = "aarch64";
          target = "aarch64-unknown-none-elf";
        };
        tools = "${source [
          "/projects/aarch64-user-ios-minimum/tools/catalog_objects.py"
          "/projects/aarch64-user-ios-minimum/tools/collect_objects.py"
        ]}/projects/aarch64-user-ios-minimum/tools";
        exclusions = root + "/projects/${project}/ios-catalog-exclusions.json";
      in
      pkgs.runCommand "scarlet-ios-inputs-${project}"
        {
          nativeBuildInputs = [
            pkgs.python3
            pkgs.e2fsprogs
          ];
          passthru = { inherit images; };
        }
        ''
          mkdir -p $out/objects staging/initramfs staging/rootfs
          ln -s ${images}/initramfs-${project}.cpio $out/initramfs.cpio
          ln -s ${images}/rootfs-${project}.ext2 $out/root.ext2
          ln -s ${fixtures}/scheduler.elf $out/scheduler.elf
          python3 ${tools}/collect_objects.py unpack ${images}/initramfs-${project}.cpio staging/initramfs
          # debugfs reports a failed extraction only on its output.
          debugfs -R "rdump / staging/rootfs" ${images}/rootfs-${project}.ext2 2>&1 \
            | grep -v "while changing ownership of" || true
          test -e staging/rootfs/init && test -e staging/initramfs/init
          python3 ${tools}/catalog_objects.py \
            ${lib.optionalString (builtins.pathExists exclusions) "--exclusions ${exclusions}"} \
            staging/initramfs staging/rootfs > catalog
          test -s catalog
          python3 ${tools}/collect_objects.py collect catalog $out
        '';
  };

  image =
    {
      project,
      arch,
      target,
      # The kernel for a boot image; hosted projects pass theirs at run time.
      kernel ? null,
      # Paths of other projects' published files, by `<repo>/<path>`, that
      # replace or add to the published ones.
      external ? { },
      # Image names to compose; all of the project's when empty.
      images ? [ ],
      name ? "scarlet-image-${project}",
      # The layout to take the project's images from.
      layout ? layoutWith { inherit arch external; },
    }:
    let
      all = layout.images project;
      # The images an image is composed from, by name.
      parts =
        image:
        image.deps or [ ]
        ++ map (layer: layer.source) (lib.filter (layer: layer.kind == "image") (image.layers or [ ]))
        ++ map (partition: partition.source) (image.partitions or [ ]);
      closure =
        names:
        let
          more = lib.unique (names ++ lib.concatMap (name: parts all.${name}) names);
        in
        if more == names then names else closure more;
    in
    scarlet-sdk.lib.mkImages (
      {
        inherit pkgs sdk target name;
        # mkImages takes every layer of what it is given as an input, so it is
        # given only the selected images and those they are composed from.
        images = if images == [ ] then all else lib.getAttrs (closure images) all;
        select = images;
      }
      // lib.optionalAttrs (kernel != null) (
        {
          kernel = "${kernel}/kernel.elf";
        }
        # Limine's UEFI loader for the architecture, where Limine boots it.
        // lib.optionalAttrs (limineLoader ? ${arch}) {
          limineEfi = limine.efi limineLoader.${arch};
        }
      )
    );
in
rec {
  # The loader that the x86-64 kernel test runner puts into its boot image.
  limine-efi-x86_64 = limine.efi limineLoader.x86_64;
  # The loader for Bochs, which has BIOS firmware.
  limine-bios-x86_64 = limine.bios;

  scarlet-kernel-aarch64-limine-full = kernel {
    project = "aarch64-limine-full";
    target = "aarch64-unknown-none-elf";
    vendorHash = "sha256-lnAgY8/tKYBr2Cz+TDxibug7FwOciIOj82/D5Uj5FmE=";
  };

  # The bundles as plain layer lists, for other projects' lib.mkImages images
  # (the flake's `bundles` output). Architectures evaluate only when used.
  bundles = lib.genAttrs [ "aarch64" "riscv64" "x86_64" ] (arch: (layout arch { }).bundles);

  scarlet-kernel-riscv32-sbi-desktop = kernel {
    project = "riscv32-sbi-desktop";
    target = "riscv32ima-unknown-none-elf";
    vendorHash = "sha256-GC2ZXT+6Sl+9/zmuf/RqCaJv5NSbAP3T6HD7r4CRBtA=";
  };

  # The console-only initramfs and root filesystem QEMU boots with the
  # kernel above, through OpenSBI.
  scarlet-image-riscv32-sbi-desktop = image {
    project = "riscv32-sbi-desktop";
    arch = "riscv32";
    target = "riscv32ima-unknown-none-elf";
    kernel = scarlet-kernel-riscv32-sbi-desktop;
  };

  # Every package of nix/crates.nix that some bundle or image installs from,
  # for building them together.
  scarlet-userspace-aarch64 = pkgs.linkFarm "scarlet-userspace-aarch64" (layout "aarch64" { }).built.crates;
  scarlet-userspace-riscv32 = pkgs.linkFarm "scarlet-userspace-riscv32" (layout "riscv32" { }).built.crates;
  scarlet-userspace-x86_64 = pkgs.linkFarm "scarlet-userspace-x86_64" (layout "x86_64" { }).built.crates;

  scarlet-ios-fixtures = ios.fixtures;
  # The iOS projects' images, and what their apps package from them.
  scarlet-image-aarch64-user-ios-minimum = (ios.inputs "aarch64-user-ios-minimum").images;
  scarlet-image-aarch64-user-ios-desktop = (ios.inputs "aarch64-user-ios-desktop").images;
  scarlet-ios-inputs-aarch64-user-ios-minimum = ios.inputs "aarch64-user-ios-minimum";
  scarlet-ios-inputs-aarch64-user-ios-desktop = ios.inputs "aarch64-user-ios-desktop";

  # The hypervisor-enabled kernel of the crosvm bring-up project.
  scarlet-kernel-aarch64-limine-crosvm = kernel {
    project = "aarch64-limine-crosvm";
    target = "aarch64-unknown-none-elf";
    vendorHash = "sha256-lr1V3WFqlU0gOBiP54XNMJv0eVg1+Qy3e9Gp7jzsh0I=";
  };

  # Its fixture profiles (projects/aarch64-limine-crosvm/images.nix) have no
  # outputs until a scarlet-bundle-linux release publishes crosvm and the
  # Linux guest: their archives are fetched from it. Then they are
  #
  #   scarlet-image-aarch64-limine-crosvm = image {
  #     project = "aarch64-limine-crosvm";
  #     arch = "aarch64";
  #     target = "aarch64-unknown-none-elf";
  #     kernel = scarlet-kernel-aarch64-limine-crosvm;
  #     images = [ "boot" "rootfs" ];
  #   };
  #   scarlet-image-aarch64-limine-crosvm-linux = image {
  #     ... the same, with
  #     images = [ "linux-boot" "linux-rootfs" ];
  #     name = "scarlet-image-aarch64-limine-crosvm-linux";
  #   };

  scarlet-image-aarch64-limine-minimal = image {
    project = "aarch64-limine-minimal";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
    kernel = scarlet-kernel-aarch64-limine-full;
  };

  # Needs the external artifacts other projects publish; evaluation names any
  # that are still missing.
  scarlet-image-aarch64-limine-full = image {
    project = "aarch64-limine-full";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
    kernel = scarlet-kernel-aarch64-limine-full;
  };

  # The kernel of the full project booted as a Linux Image, for ARMv8.0 CPUs
  # as well: its BSP has a target without LSE atomics. Beside kernel.elf is
  # Image, the arm64 Image QEMU loads; .ksym is allocatable but has no
  # address, so it is left out of it.
  scarlet-kernel-aarch64-linuxboot-full =
    let
      built = kernel {
        project = "aarch64-linuxboot-full";
        target = "aarch64-linuxboot-full-none-elf";
        targetFile = "/projects/aarch64-linuxboot-full/bsp/targets/aarch64-linuxboot-full-none-elf.json";
        vendorHash = "sha256-JumKWrp8vWtEpRKKCe95fXSDzmFSsF1I4rS7Q6swdQ8=";
      };
    in
    pkgs.runCommand "scarlet-kernel-aarch64-linuxboot-full" { nativeBuildInputs = [ pkgs.llvmPackages.llvm ]; } ''
      mkdir -p $out
      cp ${built}/kernel.elf ${built}/kernel.json $out/
      llvm-objcopy --remove-section=.ksym -O binary $out/kernel.elf $out/Image
    '';

  # The initramfs of aarch64-limine-full and aarch64-linuxboot-full, which
  # `nix run .#run-aarch64-linuxboot-full` gives QEMU.
  scarlet-initramfs-aarch64-full = image {
    project = "aarch64-limine-full";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
    kernel = null;
    images = [ "initramfs" ];
    name = "scarlet-initramfs-aarch64-full";
  };

  # The initramfs and root filesystem of the full project booted as a Linux
  # Image: those of aarch64-limine-full. QEMU loads its kernel, so no image
  # holds one.
  scarlet-image-aarch64-linuxboot-full = image {
    project = "aarch64-linuxboot-full";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
  };

  # What `nix run .#run-aarch64-limine-full` boots: the kernel and initramfs
  # on a boot partition whose kernel command line takes the root filesystem
  # from a second disk. Only the packages the initramfs installs from are
  # built, though each with every binary any image installs from it.
  scarlet-boot-aarch64-limine-full = image {
    project = "aarch64-limine-full";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
    kernel = scarlet-kernel-aarch64-limine-full;
    images = [ "split-boot" ];
    name = "scarlet-boot-aarch64-limine-full";
  };

  # The root filesystem a new disk starts from
  # (`nix run .#new-rootfs-aarch64-full`). It holds no kernel. It is named
  # after the image, not the project: aarch64-linuxboot-full boots it too.
  scarlet-rootfs-aarch64-full = image {
    project = "aarch64-limine-full";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
    kernel = null;
    images = [ "rootfs" ];
    name = "scarlet-rootfs-aarch64-full";
  };

  scarlet-kernel-riscv64-limine-full = kernel {
    project = "riscv64-limine-full";
    target = "riscv64gc-unknown-none-elf";
    vendorHash = "sha256-8F5MxE01y0O2vuIwuHFkspZxaWzZfdCEMykRlPxH4nQ=";
  };

  scarlet-userspace-riscv64 = pkgs.linkFarm "scarlet-userspace-riscv64" (layout "riscv64" { }).built.crates;

  scarlet-image-riscv64-limine-full = image {
    project = "riscv64-limine-full";
    arch = "riscv64";
    target = "riscv64gc-unknown-none-elf";
    kernel = scarlet-kernel-riscv64-limine-full;
  };

  scarlet-initramfs-riscv64-limine-full = image {
    project = "riscv64-limine-full";
    arch = "riscv64";
    target = "riscv64gc-unknown-none-elf";
    kernel = scarlet-kernel-riscv64-limine-full;
    images = [ "initramfs" ];
    name = "scarlet-initramfs-riscv64-limine-full";
  };

  # The boot partition, with the kernel command line taking the root
  # filesystem from the disk's second partition.
  scarlet-esp-riscv64-limine-full = image {
    project = "riscv64-limine-full";
    arch = "riscv64";
    target = "riscv64gc-unknown-none-elf";
    kernel = scarlet-kernel-riscv64-limine-full;
    images = [ "boot" ];
    name = "scarlet-esp-riscv64-limine-full";
  };

  # The boot partition for a root filesystem on its own disk.
  scarlet-boot-riscv64-limine-full = image {
    project = "riscv64-limine-full";
    arch = "riscv64";
    target = "riscv64gc-unknown-none-elf";
    kernel = scarlet-kernel-riscv64-limine-full;
    images = [ "split-boot" ];
    name = "scarlet-boot-riscv64-limine-full";
  };

  scarlet-rootfs-riscv64-limine-full = image {
    project = "riscv64-limine-full";
    arch = "riscv64";
    target = "riscv64gc-unknown-none-elf";
    kernel = scarlet-kernel-riscv64-limine-full;
    images = [ "rootfs" ];
    name = "scarlet-rootfs-riscv64-limine-full";
  };

  scarlet-kernel-x86_64-limine-desktop = kernel {
    project = "x86_64-limine-desktop";
    target = "x86_64-unknown-none-elf";
    vendorHash = "sha256-sQC7dCsPVmRMb4tgcVfsbzAX2GNjO2vxgyhzjQbIyh8=";
  };

  scarlet-image-x86_64-limine-desktop = image {
    project = "x86_64-limine-desktop";
    arch = "x86_64";
    target = "x86_64-unknown-none-elf";
    kernel = scarlet-kernel-x86_64-limine-desktop;
  };

  # What `nix run .#run-x86_64-limine-desktop` boots, with the root filesystem
  # on its own disk, and what `nix run .#new-rootfs-x86_64-desktop` copies to
  # that disk.
  scarlet-boot-x86_64-limine-desktop = image {
    project = "x86_64-limine-desktop";
    arch = "x86_64";
    target = "x86_64-unknown-none-elf";
    kernel = scarlet-kernel-x86_64-limine-desktop;
    images = [ "split-boot" ];
    name = "scarlet-boot-x86_64-limine-desktop";
  };

  scarlet-rootfs-x86_64-desktop = image {
    project = "x86_64-limine-desktop";
    arch = "x86_64";
    target = "x86_64-unknown-none-elf";
    kernel = null;
    images = [ "rootfs" ];
    name = "scarlet-rootfs-x86_64-desktop";
  };

  # The initramfs and root filesystem the Linux hosted kernel boots.
  scarlet-image-aarch64-user-linux-minimum = image {
    project = "aarch64-user-linux-minimum";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
  };

  # Scarlet as a program for Scarlet. Without symbols it is bin/scarlet, the
  # file to put on the host's root filesystem.
  scarlet-kernel-aarch64-user-scarlet-desktop =
    let
      built = kernel {
        project = "aarch64-user-scarlet-desktop";
        target = "aarch64-unknown-scarlet";
        hosted = true;
        paths = [ "/projects/aarch64-user-scarlet-minimum/bsp" ] ++ hostedDevices;
        vendorHash = "sha256-giY8Hdsp44beOln7QbySJFQ7Jpwpu0szhseMTthf0KA=";
      };
    in
    pkgs.runCommand "scarlet-kernel-aarch64-user-scarlet-desktop" { nativeBuildInputs = [ pkgs.llvmPackages.llvm ]; } ''
      mkdir -p $out/bin
      cp ${built}/kernel.elf ${built}/kernel.json $out/
      llvm-strip -o $out/bin/scarlet $out/kernel.elf
    '';

  # The initramfs and root filesystem the macOS hosted kernel boots.
  scarlet-image-aarch64-user-macos-full = image {
    project = "aarch64-user-macos-full";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
  };

  # The initramfs and root filesystem of the macOS container host (scbox).
  scarlet-image-aarch64-user-macos-containers = image {
    project = "aarch64-user-macos-containers";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
    layout = containersLayout;
  };

  scarlet-kernel-aarch64-limine-microvm = kernel {
    project = "aarch64-limine-microvm";
    target = "aarch64-unknown-none-elf";
    vendorHash = "sha256-jPc08tBvxLhEDY6Hlp7hkIanXTDFt++DCIYdlTnS3ZY=";
  };

  # `nix run .#run-aarch64-limine-microvm`: the hypervisor kernel and the
  # initramfs whose /init starts Firecracker from the root disk.
  scarlet-boot-aarch64-limine-microvm = image {
    project = "aarch64-limine-microvm";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
    kernel = scarlet-kernel-aarch64-limine-microvm;
    images = [ "boot" ];
    name = "scarlet-boot-aarch64-limine-microvm";
  };

  # The root filesystem a new microvm disk starts from: Scarlet userspace,
  # Buildroot Linux, Firecracker and its guest.
  scarlet-rootfs-aarch64-microvm = image {
    project = "aarch64-limine-microvm";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
    kernel = null;
    images = [ "rootfs" ];
    name = "scarlet-rootfs-aarch64-microvm";
  };
}
# Hosted kernels are host programs, built only on the host they run on.
// lib.optionalAttrs (system == "aarch64-darwin") rec {
  # Scarlet as a macOS program, run by
  # projects/aarch64-user-macos-full/tools/run_macos.sh.
  scarlet-kernel-aarch64-user-macos-full = kernel {
    project = "aarch64-user-macos-full";
    target = "aarch64-apple-darwin";
    hosted = true;
    entitlements = root + "/nix/hosted-hypervisor.entitlements";
    paths = hostedDevices;
    vendorHash = "sha256-xP4mjNnQyKrgVrg082pvAZMYoNt3y/1+Izw598nCNOE=";
  };

  # The macOS container host's kernel, a macOS program.
  scarlet-kernel-aarch64-user-macos-containers = kernel {
    project = "aarch64-user-macos-containers";
    target = "aarch64-apple-darwin";
    hosted = true;
    entitlements = root + "/nix/hosted-hypervisor.entitlements";
    # The host reads scbox's command line with the guest's definition.
    paths = [
      "/user/containers/cli"
      "/user/containers/engine"
    ]
    ++ hostedDevices;
    vendorHash = "sha256-eDjI/WQ9PQAdBxbOcZBD0GIkp3WLwe4usRQ7xbSG+Eg=";
  };

  # `scbox` for macOS: the container host's kernel as bin/scbox, which finds
  # its images in share/scbox. `nix profile install .#scbox` puts it on PATH.
  scbox =
    let
      kernel = scarlet-kernel-aarch64-user-macos-containers;
      images = image {
        project = "aarch64-user-macos-containers";
        arch = "aarch64";
        target = "aarch64-unknown-none-elf";
        layout = containersLayout;
      };
      tools = "${source [
        "/projects/aarch64-user-macos-containers/tools/sparse_image.py"
      ]}/projects/aarch64-user-macos-containers/tools";
    in
    pkgs.runCommand "scbox"
      {
        meta.mainProgram = "scbox";
        nativeBuildInputs = [
          pkgs.e2fsprogs
          pkgs.python3
        ];
      }
      ''
        mkdir -p $out/bin $out/share/scbox
        # Signed with the hypervisor entitlement (see the kernel's).
        cp ${kernel}/kernel.elf $out/bin/scbox
        ln -s ${images}/initramfs-aarch64-containers.cpio $out/share/scbox/
        ln -s ${images}/rootfs-aarch64-containers.ext2 $out/share/scbox/
        # The data disk a new home starts with: an empty filesystem for the
        # guest's image store, shipped as its blocks that are not zero.
        E2FSPROGS_FAKE_TIME=1 mke2fs -q -F -t ext2 -b 4096 -i 65536 -L scbox-data \
          -U clear -O ^dir_index -E root_owner=0:0 data.ext2 64G
        python3 ${tools}/sparse_image.py data.ext2 $out/share/scbox/data.sparse
        rm data.ext2
      '';
}
