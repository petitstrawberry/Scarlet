# Nix-built Scarlet images. Each image is composed by `cargo scarlet compose`
# from separately built derivations: the kernel (scarlet-sdk lib.mkKernel),
# userspace artifacts (artifacts.nix) and boot assets. The kernel does not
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
  sourceWithProject = project: paths: lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions ([ (projectFiles project) ] ++ map (path: root + path) paths);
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
  };

  kernel =
    {
      project,
      target,
      vendorHash,
    }:
    let
      src = sourceWithProject project [
        "/kernel"
        "/modules"
        # Userspace crates the kernel and its hosted runtime depend on.
        "/user/lib/scarlet-abi"
        "/user/lib/scarlet-loader-core"
      ];
      vendor = rustNix.lib.vendorCargoDeps {
        inherit pkgs;
        name = "scarlet-kernel-${project}";
        lockFile = "${src}/projects/${project}/bsp/Cargo.lock";
        hash = vendorHash;
      };
    in
    scarlet-sdk.lib.mkKernel {
      inherit pkgs sdk toolchain;
      name = "scarlet-kernel-${project}";
      project = "${src}/projects/${project}";
      target = "${src}/kernel/targets/${target}.json";
      cargoConfig = "${vendor}/.cargo/config.toml";
      cargoLock = "${src}/projects/${project}/bsp/Cargo.lock";
    };

  # `input:external/...` artifacts that other projects publish in their flakes.
  published =
    arch:
    let
      sgfx = projects.sgfx.packages.${system};
      ui = projects.scarlet-ui.packages.${system};
      vulkan = projects.vulkan-loader.packages.${system};
      # A project's `scarlet-<arch>` output bound to identities, each at a path
      # inside it ("" for the whole tree), where the project publishes one.
      app =
        project: paths:
        let
          packages = projects.${project}.packages.${system} or { };
          out = packages."scarlet-${arch}";
        in
        lib.optionalAttrs (packages ? "scarlet-${arch}") (
          lib.mapAttrs (_: path: if path == "" then out else "${out}/${path}") paths
        );
    in
    lib.optionalAttrs (sgfx ? "scarlet-${arch}") {
      "input:external/sgfx/platforms/scarlet" = sgfx."scarlet-${arch}";
    }
    // lib.optionalAttrs (sgfx ? "scarlet-${arch}-vulkan") {
      "input:external/sgfx/libvulkan_sgfx.so" = "${sgfx."scarlet-${arch}-vulkan"}/lib/libvulkan_sgfx.so";
    }
    // lib.optionalAttrs (ui ? "scarlet-${arch}-window") {
      "input:external/scarlet-ui/libscarlet_ui_window.so" = "${ui."scarlet-${arch}-window"}/lib/libscarlet_ui_window.so";
    }
    // lib.optionalAttrs (ui ? "scarlet-${arch}-widget-factory") {
      "input:external/scarlet-ui/examples/widget-factory/scarlet-ui-widget-factory" = "${ui."scarlet-${arch}-widget-factory"}/bin/scarlet-ui-widget-factory";
    }
    // lib.optionalAttrs (vulkan ? "scarlet-${arch}") {
      "input:external/Vulkan-Loader/native" = vulkan."scarlet-${arch}";
    }
    // app "carmine" { "input:external/carmine/carmine" = "bin/carmine"; }
    // app "boxcraft" { "input:external/boxcraft/boxcraft" = "bin/boxcraft"; }
    // app "vellum" { "input:external/vellum/vellum" = "bin/vellum"; }
    // app "cadence" { "input:external/cadence/platforms/scarlet" = ""; }
    // app "resonara" { "input:external/resonara/platforms/scarlet" = ""; }
    // app "moonlight-scarlet" { "input:external/moonlight-scarlet/moonlight" = "bin/moonlight"; }
    // app "yt-for-scarlet" {
      "input:external/yt-for-scarlet/yt" = "bin/yt";
      "input:external/yt-for-scarlet/yt-gui" = "bin/yt-gui";
    }
    // app "blitz" { "input:external/blitz/apps/scarlet-browser/blitz" = "bin/blitz"; }
    // app "easyrpg-player-scarlet" { "input:external/easyrpg-player-scarlet" = ""; }
    // app "scarlet-bundle-linux-games" {
      "input:external/scarlet-bundle-linux-games/bundles/openttd" = "";
    };

  artifacts =
    arch: external:
    import ./artifacts.nix {
      inherit pkgs sdk rustNix arch buildEnv;
      external = published arch // external;
      src = source [
        "/.cargo"
        "/user"
      ];
    };

  # `input:` identities and archive URLs an artifact project's images use,
  # following its bundles (tools/artifacts/generate.py output).
  imageInputs =
    arch: manifest: selected:
    let
      inputsOf =
        file: layers:
        lib.concatMap (
          layer:
          if layer.kind == "copy" && lib.hasPrefix "input:" layer.source then
            [ layer.source ]
          # Archives limited to other architectures are not composed.
          else if layer.kind == "archive" && builtins.elem arch (layer.architectures or [ arch ]) then
            [ (builtins.replaceStrings [ "{arch}" ] [ arch ] layer.url) ]
          else if layer.kind == "bundle" then
            let
              path = dirOf file + "/${builtins.replaceStrings [ "{arch}" ] [ arch ] layer.path}";
            in
            inputsOf path (lib.importTOML path).layers or [ ]
          else
            [ ]
        ) layers;
      images = (lib.importTOML manifest).images;
      # The selected images and the images they are built from.
      closure =
        names:
        let
          next = lib.unique (names ++ lib.concatMap (name: images.${name}.deps or [ ]) names);
        in
        if next == names then names else closure next;
      chosen = if selected == [ ] then builtins.attrValues images else map (name: images.${name}) (closure selected);
    in
    lib.unique (lib.concatMap (image: inputsOf manifest image.layers or [ ]) chosen);

  image =
    {
      project,
      arch,
      target,
      kernel,
      # Paths for `input:external/...` artifacts of other projects that replace
      # or add to the published ones, e.g. a local build while developing one.
      external ? { },
      # Image names to compose; all of the project's when empty.
      images ? [ ],
      name ? "scarlet-image-${project}",
    }:
    let
      built = artifacts arch external;
      used = imageInputs arch (root + "/projects/${project}/artifact-${arch}/scarlet.toml") images;
      unbound = builtins.filter (identity: !(built.bindings ? ${identity})) used;
    in
    if unbound != [ ] then
      throw "${project}: no artifact for ${lib.concatStringsSep ", " unbound}; other projects publish these"
    else
      scarlet-sdk.lib.mkImage {
        inherit pkgs sdk target images name;
        bindings = lib.getAttrs used built.bindings;
        # Artifact bundles reference each other and files below user/lib.
        project = "${
          sourceWithProject project [
            "/bundles"
            "/user/lib/scarlet-vulkan"
          ]
        }/projects/${project}/artifact-${arch}";
        kernel = if kernel == null then null else "${kernel}/kernel.elf";
        limineEfi = limine.efi
          {
            aarch64 = "BOOTAA64.EFI";
            riscv64 = "BOOTRISCV64.EFI";
          }
          .${arch};
      };
in
rec {
  scarlet-kernel-aarch64-limine-full = kernel {
    project = "aarch64-limine-full";
    target = "aarch64-unknown-none-elf";
    vendorHash = "sha256-lnAgY8/tKYBr2Cz+TDxibug7FwOciIOj82/D5Uj5FmE=";
  };

  # Every userspace artifact that has a Nix build, for building them together.
  scarlet-artifacts-aarch64 =
    let
      built = artifacts "aarch64" { };
      entries = lib.filterAttrs (_: drv: (builtins.tryEval "${drv}").success) (
        lib.mapAttrs' (name: lib.nameValuePair "groups/${name}") built.groups
        // lib.mapAttrs' (name: lib.nameValuePair "apps/${name}") built.apps
        // lib.mapAttrs' (name: lib.nameValuePair "scripts/${name}") built.scripts
      );
    in
    pkgs.linkFarm "scarlet-artifacts-aarch64" entries;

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

  # What `nix run .#run-aarch64-limine-full` boots: the kernel and initramfs
  # on a boot partition whose kernel command line takes the root filesystem
  # from a second disk. Only the initramfs's userspace is built.
  scarlet-boot-aarch64-limine-full = image {
    project = "aarch64-limine-full";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
    kernel = scarlet-kernel-aarch64-limine-full;
    images = [ "split-boot" ];
    name = "scarlet-boot-aarch64-limine-full";
  };

  # The root filesystem a new disk starts from
  # (`nix run .#new-disk-aarch64-limine-full`). It holds no kernel.
  scarlet-rootfs-aarch64-limine-full = image {
    project = "aarch64-limine-full";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
    kernel = null;
    images = [ "rootfs" ];
    name = "scarlet-rootfs-aarch64-limine-full";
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
  scarlet-rootfs-aarch64-limine-microvm = image {
    project = "aarch64-limine-microvm";
    arch = "aarch64";
    target = "aarch64-unknown-none-elf";
    kernel = null;
    images = [ "rootfs" ];
    name = "scarlet-rootfs-aarch64-limine-microvm";
  };

  scarlet-kernel-riscv64-limine-full = kernel {
    project = "riscv64-limine-full";
    target = "riscv64gc-unknown-none-elf";
    vendorHash = lib.fakeHash;
  };

  # `nix run .#run-riscv64-limine-full`, as for AArch64 full.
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
    kernel = null;
    images = [ "rootfs" ];
    name = "scarlet-rootfs-riscv64-limine-full";
  };
}
