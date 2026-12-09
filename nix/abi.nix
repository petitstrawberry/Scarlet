# Userspace ABIs other than the Scarlet targets' own. This file is the one
# place that defines them; an image selects one, and everything else passes
# it along unchanged. Without an ABI, nothing here takes part in a build.
#
# An ABI rewrites the arguments of scarlet-rust-nix's buildRustPackage, so it
# applies the same way to this repository's packages (nix/userspace.nix) and
# to other projects' flakes, whose own recipes are rebuilt with it
# (`rebuildFlake`).
{
  pkgs,
  # scarlet-rust-nix: the toolchain and buildRustPackage.
  rustNix,
}:
let
  inherit (pkgs) lib;

  mkAbi =
    {
      name,
      # Rust flags for aarch64-unknown-scarlet code: codegen flags, which the
      # standard library is built with as well, and link flags.
      codegen,
      link,
      # C and C++ flags for the same code.
      cflags,
    }:
    let
      triple = "aarch64-unknown-scarlet";
      inherit (pkgs.stdenv.hostPlatform) system;
      toolchain = rustNix.packages.${system}.scarlet-rust-toolchain;
      rustflagsConfig =
        file: rustflags:
        pkgs.writeText file ''
          [target.${triple}]
          rustflags = ${builtins.toJSON rustflags}
        '';

      # The target's prebuilt standard library has the target's own ABI. Like
      # the Rust toolchain's own, this sysroot has the library built once with
      # the ABI's flags (and aborting panics), and the target's start object.
      # Packages build against it rather than with -Zbuild-std, which cannot
      # build crates that rename a dependency to `std` (Symphonia does).
      sysroot = rustNix.lib.buildRustPackage {
        inherit pkgs;
        name = "scarlet-abi-${name}-sysroot";
        src = pkgs.writeTextDir "Cargo.toml" ''
          [package]
          name = "sysroot"
          version = "0.0.0"
          edition = "2024"

          [[bin]]
          name = "sysroot"
          path = "${pkgs.writeText "main.rs" "fn main() {}\n"}"

          [profile.release]
          panic = "abort"
        '';
        lockFile = null;
        target = triple;
        bins = [ "sysroot" ];
        cargoConfigs = [ (rustflagsConfig "scarlet-abi-${name}-library.toml" codegen) ];
        extraCargoArgs = [
          "-Ztrim-paths"
          "-Zbuild-std=std,panic_abort"
          "-Zbuild-std-features=compiler-builtins-mem"
        ];
        postInstall = ''
          rm -r $out/bin
          library=$out/lib/rustlib/${triple}/lib
          mkdir -p $library
          cp "$CARGO_TARGET_DIR"/${triple}/release/deps/*.rlib $library/
          cp ${toolchain}/lib/rustlib/${triple}/lib/scarlet-crt0.o $library/
        '';
      };

      cargoConfig = rustflagsConfig "scarlet-abi-${name}.toml" (
        [
          "--sysroot"
          "${sysroot}"
        ]
        ++ codegen
        ++ lib.concatMap (flag: [
          "-C"
          "link-arg=${flag}"
        ]) link
      );
      # Build scripts that compile C for Scarlet with the native compiler.
      wrapCompiler =
        variable: compiler:
        pkgs.writeShellScript "scarlet-abi-${name}-${variable}" ''
          exec ${compiler} ${cflags} "$@"
        '';
      underscored = builtins.replaceStrings [ "-" ] [ "_" ] triple;

      apply =
        args:
        let
          env = args.env or { };
        in
        # The name stays, so the package's vendored crates are shared with its
        # build for the target's own ABI.
        args
        // {
          cargoConfigs = (args.cargoConfigs or [ ]) ++ [ cargoConfig ];
          # A package that builds the standard library itself builds it
          # against the ABI's sysroot instead.
          extraCargoArgs = lib.filter (arg: !lib.hasPrefix "-Zbuild-std" arg) (args.extraCargoArgs or [ ]);
          env =
            env
            // {
              "CFLAGS_${underscored}" = lib.concatStringsSep " " (lib.optional (env ? "CFLAGS_${underscored}") env."CFLAGS_${underscored}" ++ [ cflags ]);
              "CXXFLAGS_${underscored}" = lib.concatStringsSep " " (lib.optional (env ? "CXXFLAGS_${underscored}") env."CXXFLAGS_${underscored}" ++ [ cflags ]);
            }
            // lib.mapAttrs wrapCompiler (lib.getAttrs (lib.intersectLists [ "SCARLET_NATIVE_CC" "SCARLET_NATIVE_CXX" ] (lib.attrNames env)) env);
        };

      # scarlet-rust-nix whose buildRustPackage builds with this ABI.
      rebuildWith = original: original // { lib = original.lib // { buildRustPackage = args: original.lib.buildRustPackage (apply args); }; };
    in
    {
      inherit name apply sysroot;
      # Another project's flake (an input of this one) evaluated again from its
      # own source, with its scarlet-rust-nix input building with this ABI.
      rebuildFlake =
        input:
        let
          flake = import "${input}/flake.nix";
          inputs = lib.mapAttrs (
            inputName: value: if lib.elem inputName [ "scarlet-rust-nix" "scarlet-rust-toolchain" ] then rebuildWith value else value
          ) (input.inputs or { });
        in
        flake.outputs (inputs // { self = input; });
    };
in
{
  # Guest code of the hosted iOS BSP runs natively inside an iOS app, where
  # x18 belongs to the platform and pages are 16 KiB. It reserves x18, is
  # position-independent and keeps each loadable segment on its own 16 KiB
  # pages. C code reserves x18 as well. This is an interim ABI for the iOS
  # projects; see projects/aarch64-user-ios-minimum/README.md.
  ios = mkAbi {
    name = "ios";
    codegen = [
      "-Zfixed-x18"
      "-C"
      "relocation-model=pic"
    ];
    link = [
      "-z"
      "max-page-size=16384"
      "-z"
      "separate-loadable-segments"
    ];
    cflags = "-ffixed-x18";
  };
}
