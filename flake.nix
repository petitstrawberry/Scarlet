{
  description = "Scarlet OS kernel development environment";

  nixConfig = {
    extra-substituters = [ "https://scarlet-rust-toolchain.cachix.org" ];
    extra-trusted-public-keys = [
      "scarlet-rust-toolchain.cachix.org-1:p+coBExi0nNTIvWF/oM9H9/1/GhwFtqGZ2Vs+4pYl6o="
    ];
  };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    scarlet-rust-toolchain.url = "github:petitstrawberry/scarlet-rust-nix/4fc8f51c28700bcdf99d3e6a9df8efe7345ccef7";
    scarlet-sdk = {
      url = "github:petitstrawberry/scarlet-sdk/ee880da911c53bf572dadeadbe2becd1bc1700d7";
      inputs.nixpkgs.follows = "nixpkgs";
      inputs.scarlet-rust-toolchain.follows = "scarlet-rust-toolchain";
    };
    # Projects that publish what the bundles install from them (`s.published`).
    sgfx = {
      url = "github:petitstrawberry/sgfx/5ae1a010bb91391b3fdf9edc1adcab61581d185a";
      inputs.scarlet-rust-nix.follows = "scarlet-rust-toolchain";
    };
    scarlet-ui = {
      url = "github:petitstrawberry/scarlet-ui/bf35624e95cb7ad6ca8edd51aeab1e4595e118ed";
      inputs.scarlet-rust-toolchain.follows = "scarlet-rust-toolchain";
    };
    vulkan-loader = {
      url = "github:petitstrawberry/Vulkan-Loader/a2006f811ca7fd571529dcf5dd49664ca5c7ebdf";
      inputs.scarlet-rust-nix.follows = "scarlet-rust-toolchain";
    };
    carmine = {
      url = "github:petitstrawberry/carmine/bcb32ad97e3dd6d2a6defe92b61e24cb3d9ee1b6";
      inputs.scarlet-rust-nix.follows = "scarlet-rust-toolchain";
    };
    boxcraft = {
      url = "github:petitstrawberry/boxcraft/07a47a64f099ac15353bf294574cc2f606299153";
      inputs.scarlet-rust-toolchain.follows = "scarlet-rust-toolchain";
    };
    vellum = {
      url = "github:petitstrawberry/vellum/7f9765c32dead1e4c791f084cf74634a8f4e29cd";
      inputs.scarlet-rust-toolchain.follows = "scarlet-rust-toolchain";
    };
    cadence = {
      url = "github:petitstrawberry/cadence/3eb1f8ab0ac319f727aa0da43f6a242f3d1496fc";
      inputs.scarlet-rust-toolchain.follows = "scarlet-rust-toolchain";
    };
    resonara = {
      url = "github:petitstrawberry/resonara/b78767ea4936a46bf7e8365854b68a2507888cdc";
      inputs.scarlet-rust-toolchain.follows = "scarlet-rust-toolchain";
    };
    moonlight-scarlet = {
      url = "github:petitstrawberry/moonlight-scarlet/56656bb5a82286232187db2c0b8aeed2a4b42cd2";
      inputs.scarlet-rust-toolchain.follows = "scarlet-rust-toolchain";
    };
    yt-for-scarlet = {
      url = "github:petitstrawberry/yt-for-scarlet/4e18ffdcdfee5c760d968ced59233ffd599ccb26";
      inputs.scarlet-rust-nix.follows = "scarlet-rust-toolchain";
    };
    blitz = {
      url = "github:petitstrawberry/blitz/7abfdf811b784d813365c04afa1030cc87d096cc";
      inputs.scarlet-rust-nix.follows = "scarlet-rust-toolchain";
    };
    easyrpg-player-scarlet = {
      url = "github:petitstrawberry/easyrpg-player-scarlet/4e672a45e97f30f6d8bd5e43caf6f8b5d2ab9e7d";
      inputs.scarlet-rust-nix.follows = "scarlet-rust-toolchain";
    };
    scarlet-bundle-linux-games.url = "github:petitstrawberry/scarlet-bundle-linux-games/fb938ff942e5049b1c6121ad5d251bfe664b0308";
    vulkan-headers-src = {
      url = "github:KhronosGroup/Vulkan-Headers/c46850864f4661461b0f6cb9922c058ffea4915e";
      flake = false;
    };
    llvm-libc-src.follows = "scarlet-sdk/llvm-src";
    macvdmtool-src = {
      url = "github:AsahiLinux/macvdmtool";
      flake = false;
    };
    qemu-scarlet = {
      url = "git+https://gitlab.com/petitstrawberry/qemu.git?ref=scarlet&rev=79b876c3620b32655e47c193be21b15517a7e392&submodules=1";
      flake = false;
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      scarlet-rust-toolchain,
      scarlet-sdk,
      sgfx,
      scarlet-ui,
      vulkan-loader,
      carmine,
      boxcraft,
      vellum,
      cadence,
      resonara,
      moonlight-scarlet,
      yt-for-scarlet,
      blitz,
      easyrpg-player-scarlet,
      scarlet-bundle-linux-games,
      vulkan-headers-src,
      llvm-libc-src,
      macvdmtool-src,
      qemu-scarlet,
    }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs supportedSystems (system: f system);

      mkSystem =
        system:
        let
          edk2-202502-overlay = final: prev: {
            edk2 = prev.edk2.overrideAttrs (finalAttrs: prevAttrs: {
              version = "202502";
              srcWithVendoring = prev.fetchFromGitHub {
                owner = "tianocore";
                repo = "edk2";
                tag = "edk2-stable${finalAttrs.version}";
                fetchSubmodules = true;
                hash = "sha256-iobC0CeWSylS9sLuXOqAmL36hl/tY+IedT/I3xQ80Ag=";
              };
              src = prev.applyPatches {
                name = "edk2-${finalAttrs.version}-unvendored-src";
                src = finalAttrs.srcWithVendoring;
                patches = [
                  (prev.fetchpatch {
                    url = "https://src.fedoraproject.org/rpms/edk2/raw/08f2354cd280b4ce5a7888aa85cf520e042955c3/f/0021-Tweak-the-tools_def-to-support-cross-compiling.patch";
                    hash = "sha256-E1/fiFNVx0aB1kOej2DJ2DlBIs9tAAcxoedym2Zhjxw=";
                  })
                ];
                postPatch = ''
                  substituteInPlace BaseTools/Conf/tools_def.template --replace-fail \
                    'DEFINE CLANGPDB_WARNING_OVERRIDES    = ' \
                    'DEFINE CLANGPDB_WARNING_OVERRIDES    = -Wno-unneeded-internal-declaration '
                '';
              };
            });
          };

          overlays = [
            edk2-202502-overlay
          ];
          pkgs = import nixpkgs {
            inherit system overlays;
          };

          rustToolchain = scarlet-rust-toolchain.packages.${system}.scarlet-rust-toolchain;

          keycodemapdb = pkgs.fetchurl {
            url = "https://gitlab.com/qemu-project/keycodemapdb/-/archive/f5772a62ec52591ff6870b7e8ef32482371f22c6/keycodemapdb-f5772a62ec52591ff6870b7e8ef32482371f22c6.tar.gz";
            hash = "sha256-0BS1M4LbsXuBlq0S9Q3n8g0O8bn31UsL5RpsuxQgkZU=";
          };

          berkeley-softfloat-3 = pkgs.fetchurl {
            url = "https://gitlab.com/qemu-project/berkeley-softfloat-3/-/archive/b64af41c3276f97f0e181920400ee056b9c88037/berkeley-softfloat-3-b64af41c3276f97f0e181920400ee056b9c88037.tar.gz";
            hash = "sha256-+q6ImBTqaikvfKA9mzbmx+lbqypkd3gEiDzIIrjUh1c=";
          };

          berkeley-testfloat-3 = pkgs.fetchurl {
            url = "https://gitlab.com/qemu-project/berkeley-testfloat-3/-/archive/e7af9751d9f9fd3b47911f51a5cfd08af256a9ab/berkeley-testfloat-3-e7af9751d9f9fd3b47911f51a5cfd08af256a9ab.tar.gz";
            hash = "sha256-56CdUdx+lsuEIskZyF/Dgz1PeIVnY4yRYu9c19tZsd8=";
          };

          virglrenderer = pkgs.virglrenderer.overrideAttrs (_finalAttrs: prevAttrs: {
            src = pkgs.fetchFromGitHub {
              owner = "petitstrawberry";
              repo = "virglrenderer";
              rev = "93cf28c5fa8506d7682deb22ba68450609abdac0";
              hash = "sha256-0EuDZWga06lw/aPRrrf/IcabBu7EFmAU9mA4DHHlAT0=";
            };
            patches = prevAttrs.patches or [ ];
            buildInputs = (prevAttrs.buildInputs or [ ]) ++ pkgs.lib.optionals pkgs.stdenv.isDarwin [
              pkgs.shaderc
              pkgs.spirv-cross
            ];
            mesonFlags = (prevAttrs.mesonFlags or [ ]) ++ [
              "-Dmetal-compute=${if pkgs.stdenv.isDarwin then "enabled" else "disabled"}"
            ];
          });

          cargo-scarlet = pkgs.rustPlatform.buildRustPackage {
            pname = "cargo-scarlet";
            version = "1.0.0";
            src = scarlet-sdk;
            buildAndTestSubdir = "cargo-scarlet";
            cargoLock.lockFile = "${scarlet-sdk}/Cargo.lock";
            nativeCheckInputs = [
              pkgs.git
              pkgs.curl
              pkgs.coreutils
              pkgs.e2fsprogs
              pkgs.mtools
            ];
          };

          cargo-scarlet-plugin-limine = pkgs.rustPlatform.buildRustPackage {
            pname = "cargo-scarlet-plugin-limine";
            version = "1.0.0";
            src = scarlet-sdk;
            buildAndTestSubdir = "cargo-scarlet-plugin-limine";
            cargoLock.lockFile = "${scarlet-sdk}/Cargo.lock";
          };

          macvdmtool =
            if pkgs.stdenv.isDarwin then
              pkgs.stdenv.mkDerivation {
                pname = "macvdmtool";
                version = "0-unstable-2024";
                src = macvdmtool-src;
                installPhase = ''
                  install -Dm755 macvdmtool $out/bin/macvdmtool
                '';
              }
            else
              null;

          rustHostTriple =
            {
              x86_64-linux = "x86_64-unknown-linux-gnu";
              aarch64-linux = "aarch64-unknown-linux-gnu";
              x86_64-darwin = "x86_64-apple-darwin";
              aarch64-darwin = "aarch64-apple-darwin";
            }
            .${system};

          rustBootstrapConfig = pkgs.writeText "scarlet-rust-bootstrap.toml" ''
            change-id = "ignore"

            [build]
            patch-binaries-for-nix = true

            [llvm]
            download-ci-llvm = false
          '';

          # Build UEFI firmware from edk2 source, cross-compiled via GCC5.
          # Patch out -Werror in the template before edksetup.sh generates tools_def.txt.
          buildOvmf =
            { crossPkgs, dscPath, pname }:
            (crossPkgs.edk2.mkDerivation dscPath {
              inherit pname;
              inherit (pkgs.edk2) version;
              hardeningDisable = [
                "format"
                "fortify"
              ];
              nativeBuildInputs = [ pkgs.acpica-tools ];
            }).overrideAttrs (finalAttrs: prevAttrs: {
              prePatch =
                prevAttrs.prePatch
                + ''
                  # Copy BaseTools to a writable location and patch -Werror
                  BT_SRC=$(readlink -f BaseTools)
                  rm -f BaseTools
                  cp -r "$BT_SRC" BaseTools
                  chmod -R u+w BaseTools
                  substituteInPlace BaseTools/Conf/tools_def.template \
                    --replace-fail "-Werror" "-Wno-error"
                '';
            });

          ovmf-riscv64 = buildOvmf {
            crossPkgs = pkgs.pkgsCross.riscv64;
            dscPath = "OvmfPkg/RiscVVirt/RiscVVirtQemu.dsc";
            pname = "OVMF-riscv64";
          };

          padFirmware =
            {
              name,
              src,
              size,
              files,
            }:
            pkgs.runCommand name { } ''
              mkdir -p "$out/FV"
              cp -r ${src}/FV/. "$out/FV/"

              pad_file() {
                local file="$1"
                local size="$2"
                local current

                current="$(${pkgs.coreutils}/bin/stat -c %s "$file")"
                if [ "$current" -gt "$size" ]; then
                  echo "$file is larger than requested pflash size $size" >&2
                  exit 1
                fi

                chmod u+w "$file"
                if [ "$current" -lt "$size" ]; then
                  dd if=/dev/zero bs=1 count="$((size - current))" status=none | tr '\000' '\377' >> "$file"
                fi
              }

              ${pkgs.lib.concatMapStringsSep "\n" (file: ''pad_file "$out/FV/${file}" "${toString size}"'') files}
            '';

          ovmf-aarch64 = buildOvmf {
            crossPkgs = pkgs.pkgsCross.aarch64-multiplatform;
            dscPath = "ArmVirtPkg/ArmVirtQemu.dsc";
            pname = "OVMF-aarch64";
          };

          ovmf-riscv64-pflash = padFirmware {
            name = "OVMF-riscv64-pflash";
            src = ovmf-riscv64;
            size = 33554432;
            files = [
              "RISCV_VIRT_CODE.fd"
              "RISCV_VIRT_VARS.fd"
            ];
          };

          ovmf-aarch64-pflash = padFirmware {
            name = "OVMF-aarch64-pflash";
            src = ovmf-aarch64;
            size = 67108864;
            files = [
              "QEMU_EFI.fd"
              "QEMU_VARS.fd"
            ];
          };

          vhostVideo = pkgs.callPackage ./nix/vhost-video-videotoolbox.nix { };

          qemu = pkgs.qemu.overrideAttrs (_finalAttrs: _prevAttrs: {
            version = "11.1.0-scarlet";
            src = qemu-scarlet;
            configureFlags = (_prevAttrs.configureFlags or [ ]) ++ pkgs.lib.optionals pkgs.stdenv.isDarwin [
              "--enable-cocoa"
              "--enable-hvf"
            ] ++ [
              "--enable-opengl"
              "--enable-virglrenderer"
              "--enable-vhost-user"
              "--disable-vhost-net"
              "--target-list=aarch64-softmmu,riscv64-softmmu,riscv32-softmmu"
            ];
            buildInputs = (_prevAttrs.buildInputs or [ ]) ++ [
              pkgs.libepoxy
              virglrenderer
            ] ++ pkgs.lib.optionals pkgs.stdenv.isDarwin [
              # QEMU 11 AArch64 HVF EL2/SME2 needs Apple SDK 15+; the
              # nixpkgs Darwin stdenv may otherwise default to SDK 14.4.
              pkgs.apple-sdk_15
            ];
            nativeBuildInputs = (_prevAttrs.nativeBuildInputs or [ ]) ++ [ pkgs.git ];
            postPatch = (_prevAttrs.postPatch or "") + ''
              ${pkgs.gnutar}/bin/tar -xf ${keycodemapdb} -C subprojects
              rm -rf subprojects/keycodemapdb
              mv subprojects/keycodemapdb-f5772a62ec52591ff6870b7e8ef32482371f22c6 subprojects/keycodemapdb
              rm -f subprojects/keycodemapdb.wrap
              ${pkgs.gnutar}/bin/tar -xf ${berkeley-softfloat-3} -C subprojects
              rm -rf subprojects/berkeley-softfloat-3
              mv subprojects/berkeley-softfloat-3-b64af41c3276f97f0e181920400ee056b9c88037 subprojects/berkeley-softfloat-3
              cp -R subprojects/packagefiles/berkeley-softfloat-3/. subprojects/berkeley-softfloat-3/
              rm -f subprojects/berkeley-softfloat-3.wrap
              ${pkgs.gnutar}/bin/tar -xf ${berkeley-testfloat-3} -C subprojects
              rm -rf subprojects/berkeley-testfloat-3
              mv subprojects/berkeley-testfloat-3-e7af9751d9f9fd3b47911f51a5cfd08af256a9ab subprojects/berkeley-testfloat-3
              cp -R subprojects/packagefiles/berkeley-testfloat-3/. subprojects/berkeley-testfloat-3/
              rm -f subprojects/berkeley-testfloat-3.wrap
            '';
            # nixpkgs creates qemu-kvm for the host architecture, but this
            # build intentionally omits x86_64-softmmu. Remove the resulting
            # dangling compatibility link on x86_64 Linux.
            postInstall = (_prevAttrs.postInstall or "") + ''
              if [ ! -e "$out/bin/qemu-system-${pkgs.stdenv.hostPlatform.qemuArch}" ]; then
                rm -f "$out/bin/qemu-kvm"
              fi
            '';
          });

          devPackages = [
            # Rust
            rustToolchain
            pkgs.cargo-make

            # Scarlet SDK
            cargo-scarlet
            cargo-scarlet-plugin-limine

            # QEMU (system emulation for riscv32, riscv64 and aarch64)
            qemu

            # Cross-compilation toolchains
            pkgs.pkgsCross.riscv64.buildPackages.gcc
            pkgs.pkgsCross.aarch64-multiplatform.buildPackages.gcc
            pkgs.llvmPackages.llvm

            # Build tools
            pkgs.bashInteractive
            pkgs.gcc
            pkgs.clang
            pkgs.lld
            pkgs.gnumake
            pkgs.autoconf
            pkgs.automake
            pkgs.libtool
            pkgs.cmake
            pkgs.ninja
            pkgs.pkg-config
            pkgs.bison
            pkgs.flex
            pkgs.meson
            pkgs.texinfo
            pkgs.which
            pkgs.file
            pkgs.patch
            pkgs.perl
            pkgs.ruby
            pkgs.gperf
            pkgs.unifdef
            pkgs.tcl
            pkgs.gnused
            pkgs.gnugrep
            pkgs.gawk
            pkgs.findutils
            pkgs.diffutils
            pkgs.gnutar
            pkgs.gzip
            pkgs.bzip2
            pkgs.xz
            pkgs.unzip
            pkgs.fontconfig
            pkgs.dejavu_fonts

            # Filesystem / image tools
            pkgs.coreutils
            pkgs.mtools
            pkgs.dosfstools
            pkgs.e2fsprogs
            pkgs.cpio

            # Device tree
            pkgs.dtc

            # Debug
            pkgs.gdb
            pkgs.picocom

            # Other dependencies
            pkgs.git
            pkgs.curl
            pkgs.wget
            pkgs.bc
            pkgs.sleuthkit
            pkgs.python3
            pkgs.python313Packages.pyserial
            pkgs.python313Packages.construct
            pkgs.rsync
            pkgs.ncurses
            pkgs.openssl
            pkgs.libffi
            pkgs.zlib
            pkgs.vim
          ] ++ pkgs.lib.optional pkgs.stdenv.isDarwin macvdmtool;

          devEnv = {
            # EFI firmware paths (consumed by run/test scripts via env vars)
            SCARLET_EFI_CODE_RV64 = "${ovmf-riscv64-pflash}/FV/RISCV_VIRT_CODE.fd";
            SCARLET_EFI_VARS_RV64 = "${ovmf-riscv64-pflash}/FV/RISCV_VIRT_VARS.fd";

            # AArch64 needs two firmware tracks today:
            # - HVF + GICv3 works with QEMU's bundled ArmVirt firmware.
            # - TCG + EL2/VHE currently needs the self-built edk2-stable202502
            #   firmware until the Limine/EDK2 handoff issue is resolved.
            SCARLET_EFI_CODE_ARM64_HVF = "${qemu}/share/qemu/edk2-aarch64-code.fd";
            SCARLET_EFI_VARS_ARM64_HVF = "${qemu}/share/qemu/edk2-arm-vars.fd";
            SCARLET_EFI_CODE_ARM64_EL2 = "${ovmf-aarch64-pflash}/FV/QEMU_EFI.fd";
            SCARLET_EFI_VARS_ARM64_EL2 = "${ovmf-aarch64-pflash}/FV/QEMU_VARS.fd";
            SCARLET_EFI_CODE_ARM64 = "${ovmf-aarch64-pflash}/FV/QEMU_EFI.fd";
            SCARLET_EFI_VARS_ARM64 = "${ovmf-aarch64-pflash}/FV/QEMU_VARS.fd";

            # Default cross C builds to plain Clang, without the native Nix
            # wrapper's host libc headers. cc-rs prefers CC_<target> over
            # TARGET_CC, so applications can still choose their compiler in
            # .cargo/config.toml (for example, yt's cross GCC). Native builds
            # continue to use HOST_CC/CC and the Nix wrapper.
          TARGET_CC = "${pkgs.llvmPackages.clang-unwrapped}/bin/clang";
            VULKAN_HEADERS_SOURCE_DIR = "${vulkan-headers-src}";
            SCARLET_LLVM_LIBC_SOURCE_DIR = "${llvm-libc-src}/libc";
            SCARLET_NATIVE_RUNTIME = "${scarlet-sdk.packages.${system}.scarlet-native-runtime}";
            SCARLET_NATIVE_CC = "${pkgs.llvmPackages_21.clang-unwrapped}/bin/clang";
            SCARLET_NATIVE_CXX = "${pkgs.llvmPackages_21.clang-unwrapped}/bin/clang++";
            SCARLET_NATIVE_AR = "${pkgs.llvmPackages_21.llvm}/bin/llvm-ar";
            SCARLET_NATIVE_RANLIB = "${pkgs.llvmPackages_21.llvm}/bin/llvm-ranlib";
            SCARLET_NATIVE_NM = "${pkgs.llvmPackages_21.llvm}/bin/llvm-nm";
            LIBCLANG_PATH = "${pkgs.llvmPackages_21.libclang.lib}/lib";
            SCARLET_PROBE_CC = "${pkgs.llvmPackages.clang-unwrapped}/bin/clang";
            # cc-rs defaults RV32 C objects to soft-float; Scarlet GC uses ilp32d.
            CFLAGS_riscv32gc_unknown_scarlet = "-march=rv32gc -mabi=ilp32d";
            CARGO_NET_GIT_FETCH_WITH_CLI = "true";
            LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [
              pkgs.stdenv.cc.cc.lib
              pkgs.xz
              pkgs.zlib
            ];
            NIX_PATH = "nixpkgs=${pkgs.path}";
            RUST_BOOTSTRAP_CONFIG = "${rustBootstrapConfig}";
            FONTCONFIG_FILE = "${pkgs.makeFontsConf { fontDirectories = [ pkgs.dejavu_fonts ]; }}";
            SCARLET_RUST_HOST_TRIPLE = rustHostTriple;
            SCARLET_RUST_TARGET_TRIPLES = "riscv32gc-unknown-scarlet riscv64gc-unknown-scarlet aarch64-unknown-scarlet";
            SCARLET_CACHED_RUST_TOOLCHAIN = "${rustToolchain}";
            SCARLET_RUST_TOOLCHAIN = "${rustToolchain}";
          } // pkgs.lib.optionalAttrs pkgs.stdenv.isDarwin {
            SCARLET_HOSTED_SLIRP = "${pkgs.libslirp}/lib/libslirp.0.dylib";
            # The runners' host video daemon (SCARLET_VHOST_USER_VIDEO=1).
            SCARLET_VHOST_USER_VIDEO_DAEMON = pkgs.lib.getExe vhostVideo;
          };

          dockerEntrypoint = pkgs.writeShellScriptBin "scarlet-dev-entrypoint" ''
            set -e

            if [ "$#" -eq 0 ]; then
              set -- bash
            fi

            export SCARLET_REPO_ROOT="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
            export SCARLET_RUST_ACTIVE_BIN="${rustToolchain}/bin"

            if [ -f "$SCARLET_REPO_ROOT/scripts/scarlet-rust-dev.sh" ]; then
              source "$SCARLET_REPO_ROOT/scripts/scarlet-rust-dev.sh"
            fi

            exec "$@"
          '';
          # Scarlet's kernels, userspace and images, and its bundles for other
          # projects' images.
          scarletNix = import ./nix/packages.nix {
            inherit pkgs scarlet-sdk;
            rustNix = scarlet-rust-toolchain;
            projects = {
              inherit
                sgfx
                scarlet-ui
                vulkan-loader
                carmine
                boxcraft
                vellum
                cadence
                resonara
                moonlight-scarlet
                yt-for-scarlet
                blitz
                easyrpg-player-scarlet
                scarlet-bundle-linux-games
                ;
            };
            # What this repository's build scripts read
            # (user/lib/scarlet-wpa/build.rs).
            buildEnv = {
              inherit (devEnv)
                SCARLET_NATIVE_RUNTIME
                SCARLET_NATIVE_CC
                ;
            };
          };
        in
        rec {
          devShell = pkgs.mkShell (
            devEnv
            // {
              packages = devPackages;
              # The Nix clang wrapper injects -fzero-call-used-regs=used-gpr
              # when zerocallusedregs is enabled. That flag is not supported for
              # riscv64-unknown-scarlet, and breaks C dependencies such as ring.
              hardeningDisable = [ "zerocallusedregs" ];
              shellHook = ''
              export PATH="${rustToolchain}/bin:$PATH"
              export SCARLET_REPO_ROOT="$(git rev-parse --show-toplevel 2>/dev/null || pwd)"
              export SCARLET_RUST_ACTIVE_BIN="${rustToolchain}/bin"
              source "$SCARLET_REPO_ROOT/scripts/scarlet-rust-dev.sh"
            '';
            }
          );

          dockerImage = pkgs.dockerTools.buildLayeredImage {
            name = "scarlet-dev";
            tag = "latest";
            maxLayers = 120;
            contents = [
              cargo-scarlet
              cargo-scarlet-plugin-limine
            ] ++ devPackages ++ [
              dockerEntrypoint
              pkgs.coreutils
              pkgs.cacert
            ];
            config = {
              WorkingDir = "/workspaces/Scarlet";
              Entrypoint = [ "/bin/scarlet-dev-entrypoint" ];
              Cmd = [ "bash" ];
              Env = [
                "PATH=/bin"
                "TARGET_CC=${devEnv.TARGET_CC}"
                "CARGO_NET_GIT_FETCH_WITH_CLI=${devEnv.CARGO_NET_GIT_FETCH_WITH_CLI}"
                "LD_LIBRARY_PATH=${devEnv.LD_LIBRARY_PATH}"
                "NIX_PATH=${devEnv.NIX_PATH}"
                "RUST_BOOTSTRAP_CONFIG=${devEnv.RUST_BOOTSTRAP_CONFIG}"
                "FONTCONFIG_FILE=${devEnv.FONTCONFIG_FILE}"
                "SCARLET_RUST_HOST_TRIPLE=${devEnv.SCARLET_RUST_HOST_TRIPLE}"
                "SCARLET_RUST_TARGET_TRIPLES=${devEnv.SCARLET_RUST_TARGET_TRIPLES}"
                "SCARLET_CACHED_RUST_TOOLCHAIN=${devEnv.SCARLET_CACHED_RUST_TOOLCHAIN}"
                "SCARLET_RUST_TOOLCHAIN=${devEnv.SCARLET_RUST_TOOLCHAIN}"
                "SCARLET_EFI_CODE_RV64=${devEnv.SCARLET_EFI_CODE_RV64}"
                "SCARLET_EFI_VARS_RV64=${devEnv.SCARLET_EFI_VARS_RV64}"
                "SCARLET_EFI_CODE_ARM64_HVF=${devEnv.SCARLET_EFI_CODE_ARM64_HVF}"
                "SCARLET_EFI_VARS_ARM64_HVF=${devEnv.SCARLET_EFI_VARS_ARM64_HVF}"
                "SCARLET_EFI_CODE_ARM64_EL2=${devEnv.SCARLET_EFI_CODE_ARM64_EL2}"
                "SCARLET_EFI_VARS_ARM64_EL2=${devEnv.SCARLET_EFI_VARS_ARM64_EL2}"
                "SCARLET_EFI_CODE_ARM64=${devEnv.SCARLET_EFI_CODE_ARM64}"
                "SCARLET_EFI_VARS_ARM64=${devEnv.SCARLET_EFI_VARS_ARM64}"
              ];
            };
          };

          inherit (scarletNix) bundles;

          packages = {
            scarlet-ca-certificates = pkgs.cacert;
            scarlet-native-runtime = scarlet-sdk.packages.${system}.scarlet-native-runtime;
          }
          // removeAttrs scarletNix [ "bundles" ]
          // pkgs.lib.optionalAttrs pkgs.stdenv.isLinux {
            scarlet-dev-image = dockerImage;
            default = dockerImage;
          }
          // pkgs.lib.optionalAttrs pkgs.stdenv.isDarwin {
            vhost-video-videotoolbox = vhostVideo;
          }
          # Also packages, so `nix build .#run-<project> -o <link>` keeps a
          # runner and what it boots from garbage collection.
          // runners;

          # Running is separate from making disks: the store holds only what
          # never changes (kernel, boot partition, the root filesystem a disk
          # starts from), and a disk is the guest's writable state, a file
          # the user names and keeps. See docs/development/qemu.md.
          runners =
            let
              # Writes a directory's files into an ext2 image
              # (tools/ext2-overlay.sh).
              ext2Overlay = pkgs.writeShellApplication {
                name = "ext2-overlay";
                runtimeInputs = [
                  # Its debugfs keeps file offsets in 32 bits and writes what is
                  # past 4 GiB of a file over the start of it.
                  (pkgs.e2fsprogs.overrideAttrs (old: {
                    postPatch = (old.postPatch or "") + ''
                      substituteInPlace misc/create_inode.c --replace-fail \
                        "write_all(ext2_file_t e2_file, ext2_off_t off" \
                        "write_all(ext2_file_t e2_file, ext2_off64_t off"
                    '';
                    doCheck = false;
                  }))
                  pkgs.coreutils
                  pkgs.findutils
                  pkgs.gawk
                  pkgs.gnugrep
                ];
                text = builtins.readFile ./tools/ext2-overlay.sh;
              };
              # run-<project>, for a project whose runner boots a read-only
              # boot partition with a root filesystem disk, and
              # new-rootfs-<rootfs>, which writes such a disk. The disk is
              # named after its root filesystem, which several projects may
              # boot: rootfs-<rootfs>.qcow2.
              diskRunners =
                {
                  project,
                  # The root filesystem's name, as in rootfs-<name>.ext2.
                  rootfsName,
                  # The boot partition: the package and its image file in it.
                  boot,
                  bootImage,
                  # The root filesystem image a new disk copies.
                  rootfs,
                  # Runner variables this project needs besides the disks.
                  env ? { },
                }:
                let
                  disk = "rootfs-${rootfsName}.qcow2";
                  newRootfs = "new-rootfs-${rootfsName}";
                  runner = pkgs.lib.fileset.toSource {
                    root = ./.;
                    fileset = pkgs.lib.fileset.unions [
                      ./tools/qemu-display.sh
                      (./projects + "/${project}/tools/run_aarch64.sh")
                    ];
                  };
                  exports = pkgs.lib.concatStrings (
                    pkgs.lib.mapAttrsToList (name: value: ''
                      export ${name}=${pkgs.lib.escapeShellArg value}
                    '') env
                  );
                  # The flake's firmware and host tools unless the caller
                  # chose other files.
                  hostFiles = pkgs.lib.concatMapStrings (name: ''
                    export ${name}="''${${name}:-${devEnv.${name}}}"
                  '') (
                    [
                      "SCARLET_EFI_CODE_ARM64_HVF"
                      "SCARLET_EFI_VARS_ARM64_HVF"
                      "SCARLET_EFI_CODE_ARM64_EL2"
                      "SCARLET_EFI_VARS_ARM64_EL2"
                      "SCARLET_EFI_CODE_ARM64"
                      "SCARLET_EFI_VARS_ARM64"
                    ]
                    ++ pkgs.lib.optional pkgs.stdenv.isDarwin "SCARLET_VHOST_USER_VIDEO_DAEMON"
                  );
                in
                {
                  # Boots the Nix-built kernel and initramfs, or another boot
                  # partition, with an existing disk as the root filesystem.
                  # Builds nothing on the disk.
                  "run-${project}" = pkgs.writeShellApplication {
                    name = "run-${project}";
                    runtimeInputs = [
                      qemu
                      pkgs.coreutils
                      pkgs.jq
                    ];
                    text = ''
                      disk=${disk}
                      boot=${boot}
                      while [ $# -gt 0 ]; do
                        case "$1" in
                          -h | --help)
                            echo "Usage: run-${project} [--boot PATH] [DISK] [runner args...]"
                            echo
                            echo "Boots the Nix-built kernel with DISK (default: ./${disk})"
                            echo "as the root filesystem. Make a disk with"
                            echo "  nix run .#${newRootfs} [DISK]"
                            echo
                            echo "--boot PATH boots another boot partition: an image file, or"
                            echo "a build of .#scarlet-boot-${project} (such as ./result)."
                            exit 0
                            ;;
                          --boot)
                            if [ $# -lt 2 ]; then
                              echo "error: --boot needs a path" >&2
                              exit 2
                            fi
                            boot="$2"
                            shift 2
                            ;;
                          --boot=*)
                            boot="''${1#--boot=}"
                            shift
                            ;;
                          *) break ;;
                        esac
                      done
                      case "''${1:-}" in
                        "" | -*) ;;
                        *)
                          disk="$1"
                          shift
                          ;;
                      esac
                      if [ -d "$boot" ]; then
                        boot="$boot/${bootImage}"
                      fi
                      if [ ! -f "$boot" ]; then
                        echo "error: no boot partition image at $boot" >&2
                        exit 1
                      fi
                      boot="$(cd "$(dirname "$boot")" && pwd)/$(basename "$boot")"
                      if [ ! -e "$disk" ]; then
                        echo "error: no disk at $disk" >&2
                        echo "Make one with: nix run .#${newRootfs} -- $disk" >&2
                        exit 1
                      fi
                      disk_dir="$(cd "$(dirname "$disk")" && pwd)"
                      disk="$disk_dir/$(basename "$disk")"
                      format="$(qemu-img info --output=json "$disk" | jq -r .format)"

                      # Runner scratch (EFI variables of this run) beside the disk.
                      mkdir -p "$disk_dir/.scarlet"
                      export SCARLET_QEMU_PROJECT_DIR="$disk_dir"
                      # The runner is a copy in the store; its logs go beside
                      # the disk, with the EFI variables.
                      export SCARLET_QEMU_HOST_ROOT="''${SCARLET_QEMU_HOST_ROOT:-$disk_dir}"
                      export SCARLET_QEMU_BOOT_IMAGE="$boot"
                      export SCARLET_QEMU_BOOT_IMAGE_READONLY=1
                      export SCARLET_QEMU_ROOTFS_IMAGE="$disk"
                      export SCARLET_QEMU_ROOTFS_IMAGE_FORMAT="$format"
                      ${exports}${hostFiles}
                      exec bash ${runner}/projects/${project}/tools/run_aarch64.sh "$@"
                    '';
                  };

                  # Writes a new disk holding a copy of the Nix-built root
                  # filesystem and, over it, the files of the directories
                  # given. The disk does not refer back to the store, and the
                  # files never enter it.
                  ${newRootfs} = pkgs.writeShellApplication {
                    name = newRootfs;
                    runtimeInputs = [
                      qemu
                      pkgs.coreutils
                      ext2Overlay
                    ];
                    text = ''
                      overlays=()
                      while [ $# -gt 0 ]; do
                        case "$1" in
                          -h | --help)
                            echo "Usage: ${newRootfs} [--overlay DIR]... [DISK]"
                            echo
                            echo "Writes a qcow2 disk (default: ./${disk}) holding the"
                            echo "Nix-built root filesystem. An existing disk is not replaced."
                            echo
                            echo "--overlay DIR also writes the files under DIR at the same"
                            echo "paths, owned by root; later directories write over earlier."
                            exit 0
                            ;;
                          --overlay)
                            if [ $# -lt 2 ]; then
                              echo "error: --overlay needs a directory" >&2
                              exit 2
                            fi
                            overlays+=("$2")
                            shift 2
                            ;;
                          --overlay=*)
                            overlays+=("''${1#--overlay=}")
                            shift
                            ;;
                          -*)
                            echo "error: unknown option $1" >&2
                            exit 2
                            ;;
                          *) break ;;
                        esac
                      done
                      if [ $# -gt 1 ]; then
                        echo "error: one disk at a time" >&2
                        exit 2
                      fi
                      disk="''${1:-${disk}}"
                      if [ -e "$disk" ]; then
                        echo "error: $disk exists; move or delete it to make a new one" >&2
                        exit 1
                      fi
                      for overlay in "''${overlays[@]}"; do
                        if [ ! -d "$overlay" ]; then
                          echo "error: $overlay is not a directory" >&2
                          exit 1
                        fi
                      done
                      tmp="$disk.partial"
                      rm -f "$tmp"
                      if [ ''${#overlays[@]} -eq 0 ]; then
                        qemu-img convert -p -f raw -O qcow2 ${rootfs} "$tmp"
                      else
                        raw="$disk.partial.raw"
                        trap 'rm -f "$raw"' EXIT
                        cp --sparse=always ${rootfs} "$raw"
                        chmod u+w "$raw"
                        for overlay in "''${overlays[@]}"; do
                          echo "Writing $overlay"
                          ext2-overlay "$raw" "$overlay"
                        done
                        qemu-img convert -p -f raw -O qcow2 "$raw" "$tmp"
                      fi
                      mv "$tmp" "$disk"
                      echo "Created $disk"
                    '';
                  };
                };
            in
            diskRunners {
              project = "aarch64-limine-full";
              rootfsName = "aarch64-full";
              boot = packages.scarlet-boot-aarch64-limine-full;
              bootImage = ".scarlet/images/esp-split-aarch64-full.img";
              rootfs = "${packages.scarlet-rootfs-aarch64-full}/.scarlet/images/rootfs-aarch64-full.ext2";
              # The disk is the virtio rootfs drive, /dev/vblk0.
              env.SCARLET_QEMU_ROOTFS_TRANSPORT = "virtio";
            }
            // diskRunners {
              project = "aarch64-limine-microvm";
              rootfsName = "aarch64-microvm";
              boot = packages.scarlet-boot-aarch64-limine-microvm;
              bootImage = ".scarlet/images/limine-aarch64-microvm.img";
              rootfs = "${packages.scarlet-rootfs-aarch64-microvm}/.scarlet/images/rootfs-aarch64-microvm.ext2";
            }
            // {
              # A disk of the full project that also holds Scarlet as a
              # program and a copy of the project's own initramfs and root
              # filesystem, for running a desktop in a window of the desktop.
              # The program writes to its root filesystem, and files of an
              # overlay belong to root, so that copy is writable for every
              # user.
              new-rootfs-aarch64-scarlet-on-scarlet =
                let
                  name = "new-rootfs-aarch64-scarlet-on-scarlet";
                  program = packages.scarlet-kernel-aarch64-user-scarlet-desktop;
                  initramfs = "${packages.scarlet-initramfs-aarch64-full}/.scarlet/images/initramfs-aarch64-full.cpio";
                  rootfs = "${packages.scarlet-rootfs-aarch64-full}/.scarlet/images/rootfs-aarch64-full.ext2";
                in
                pkgs.writeShellApplication {
                  inherit name;
                  runtimeInputs = [ pkgs.coreutils ];
                  text = ''
                    disk="''${1:-rootfs-aarch64-scarlet-on-scarlet.qcow2}"
                    case "$disk" in
                      -*)
                        echo "Usage: ${name} [DISK]"
                        echo
                        echo "Writes a disk (default: ./rootfs-aarch64-scarlet-on-scarlet.qcow2)"
                        echo "for run-aarch64-linuxboot-full. On its desktop, start Scarlet with"
                        echo "  /bin/scarlet --cpus 3 --memory 1000 /boot/initramfs.cpio /boot/root.ext2"
                        exit 0
                        ;;
                    esac
                    if [ -e "$disk" ]; then
                      echo "error: $disk exists; move or delete it to make a new one" >&2
                      exit 1
                    fi
                    # Beside the disk: the temporary directory can be too small.
                    overlay="$(mktemp -d "$(dirname "$disk")/.scarlet-overlay.XXXXXX")"
                    trap 'rm -rf "$overlay"' EXIT
                    mkdir "$overlay/bin" "$overlay/boot"
                    chmod 755 "$overlay/bin" "$overlay/boot"
                    install -m 755 ${program}/bin/scarlet "$overlay/bin/scarlet"
                    install -m 644 ${initramfs} "$overlay/boot/initramfs.cpio"
                    cp --sparse=always ${rootfs} "$overlay/boot/root.ext2"
                    chmod 666 "$overlay/boot/root.ext2"
                    ${pkgs.lib.getExe runners.new-rootfs-aarch64-full} --overlay "$overlay" "$disk"
                  '';
                };

              # The full project booted as a Linux Image: QEMU loads the
              # Nix-built kernel Image and initramfs, with a disk of
              # new-rootfs-aarch64-full as the root filesystem.
              run-aarch64-linuxboot-full =
                let
                  project = "aarch64-linuxboot-full";
                  disk = "rootfs-aarch64-full.qcow2";
                  runner = pkgs.lib.fileset.toSource {
                    root = ./.;
                    fileset = pkgs.lib.fileset.unions [
                      ./tools/qemu-display.sh
                      (./projects + "/${project}/tools/run_aarch64.sh")
                    ];
                  };
                in
                pkgs.writeShellApplication {
                  name = "run-${project}";
                  runtimeInputs = [
                    qemu
                    pkgs.coreutils
                    pkgs.jq
                  ];
                  text = ''
                    disk=${disk}
                    case "''${1:-}" in
                      -h | --help)
                        echo "Usage: run-${project} [DISK] [runner args...]"
                        echo
                        echo "Boots the Nix-built kernel Image and initramfs with DISK"
                        echo "(default: ./${disk}) as the root filesystem. Make a disk with"
                        echo "  nix run .#new-rootfs-aarch64-full [DISK]"
                        exit 0
                        ;;
                      "" | -*) ;;
                      *)
                        disk="$1"
                        shift
                        ;;
                    esac
                    if [ ! -e "$disk" ]; then
                      echo "error: no disk at $disk" >&2
                      echo "Make one with: nix run .#new-rootfs-aarch64-full -- $disk" >&2
                      exit 1
                    fi
                    disk_dir="$(cd "$(dirname "$disk")" && pwd)"
                    disk="$disk_dir/$(basename "$disk")"
                    format="$(qemu-img info --output=json "$disk" | jq -r .format)"

                    export SCARLET_QEMU_PROJECT_DIR="$disk_dir"
                    export SCARLET_QEMU_KERNEL_IMAGE=${packages.scarlet-kernel-aarch64-linuxboot-full}/Image
                    export SCARLET_QEMU_INITRAMFS=${packages.scarlet-initramfs-aarch64-full}/.scarlet/images/initramfs-aarch64-full.cpio
                    export SCARLET_QEMU_ROOTFS_IMAGE="$disk"
                    export SCARLET_QEMU_ROOTFS_IMAGE_FORMAT="$format"
                    exec bash ${runner}/projects/${project}/tools/run_aarch64.sh "$@"
                  '';
                };
            };

          apps =
            let
              app = drv: {
                type = "app";
                program = pkgs.lib.getExe drv;
              };
            in
            pkgs.lib.mapAttrs (_: app) runners
            # The iOS apps: `nix run .#ios-<project> -- image|run [options]`
            # from the repository. The BSP builds with the Scarlet toolchain
            # and Xcode; the rest of the app is these Nix-built inputs.
            // pkgs.lib.optionalAttrs (system == "aarch64-darwin") (
              pkgs.lib.genAttrs' [ "aarch64-user-ios-minimum" "aarch64-user-ios-desktop" ] (
                project:
                pkgs.lib.nameValuePair "ios-${project}" (
                  app (
                    pkgs.writeShellApplication {
                      name = "ios-${project}";
                      # Xcode's xcrun and codesign stay on the inherited PATH.
                      runtimeInputs = [ rustToolchain cargo-scarlet pkgs.git pkgs.python3 pkgs.meson pkgs.ninja pkgs.pkg-config pkgs.llvmPackages.llvm ];
                      text = ''
                        repository=$(git rev-parse --show-toplevel)
                        export SCARLET_IOS_INPUTS=${packages."scarlet-ios-inputs-${project}"}
                        exec "$repository/projects/${project}/tools/scarlet_ios.sh" "$@"
                      '';
                    }
                  )
                )
              )
            );
        };
    in
    {
      devShells = forAllSystems (system: {
        default = (mkSystem system).devShell;
      });
      packages = forAllSystems (system: (mkSystem system).packages);
      # Scarlet's bundles as layer lists for scarlet-sdk's lib.mkImages, by
      # system, architecture and name: bundles.<system>.aarch64.base.
      bundles = forAllSystems (system: (mkSystem system).bundles);
      apps = forAllSystems (system: (mkSystem system).apps);
      checks = forAllSystems (system: {
        scarlet-libc = scarlet-sdk.checks.${system}.scarlet-libc;
      });
    };
}
