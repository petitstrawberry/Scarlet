# This repository's userspace for one architecture: the Cargo packages of
# nix/crates.nix, the app bundles of their recipes and the few files that come
# from elsewhere. bundles.nix turns these into the layers bundles install.
{
  pkgs,
  sdk,
  # scarlet-rust-nix: the toolchain and its Cargo builder.
  rustNix,
  # Tracked .cargo and user trees of this repository.
  src,
  # The same trees with further repository paths, for a package outside them.
  sourceWith,
  arch,
  # Environment of the dev shell that build scripts read.
  buildEnv,
  # The binaries and libraries to build of each package of nix/crates.nix:
  # `{ <name> = { bins = [ ... ]; libs = [ ... ]; }; }`.
  wanted,
  # A userspace ABI of nix/abi.nix, or null for the target's own.
  abi ? null,
}:
let
  inherit (pkgs) lib;
  hashes = import ./userspace-hashes.nix;
  specs = lib.mapAttrs (
    name: spec:
    {
      lock = null;
      package = name;
      features = [ ];
      defaultFeatures = true;
      # Repository paths beyond .cargo and user the package builds from.
      paths = [ ];
    }
    // spec
    # Settings for one architecture only, under its name.
    // spec.${arch} or { }
    // { bins = wanted.${name}.bins or [ ]; libs = wanted.${name}.libs or [ ]; }
  ) (import ./crates.nix);
  triple =
    {
      aarch64 = "aarch64-unknown-scarlet";
      riscv64 = "riscv64gc-unknown-scarlet";
      riscv32 = "riscv32gc-unknown-scarlet";
      x86_64 = "x86_64-unknown-scarlet";
    }
    .${arch};

  # A package outside .cargo and user reads only its own paths beyond them,
  # so editing it rebuilds that package alone.
  srcOf = spec: if spec.paths == [ ] then src else sourceWith spec.paths;

  # One set of offline sources per lock file, shared by the groups built from
  # it. The ring fork generates its C headers only in a Git checkout, which a
  # vendored Git source no longer is; restore the marker its checkout had.
  cargoDeps = lib.genAttrs (lib.unique (lib.remove null (lib.mapAttrsToList (_: spec: spec.lock) specs))) (
    lock:
    rustNix.lib.vendorCargoDeps {
      inherit pkgs;
      name = lib.strings.sanitizeDerivationName "scarlet-${dirOf lock}";
      lockFile = "${srcOf (lib.findFirst (spec: spec.lock == lock) null (lib.attrValues specs))}/${lock}";
      hash = hashes.locks.${lock} or (lib.warn "no vendor hash for ${lock}" lib.fakeHash);
      fixup = ''
        for ring in $vendor/source-git-*/ring-*; do touch "$ring/.git"; done
      '';
    }
  );

  # buildRustPackage's arguments for the ABI the userspace is built for.
  withAbi = if abi == null then lib.id else abi.apply;

  build =
    name: spec: args:
    rustNix.lib.buildRustPackage (
      withAbi (
        {
          inherit pkgs;
          src = srcOf spec;
          name = "${lib.strings.sanitizeDerivationName name}-${arch}";
          target = triple;
          inherit (spec) dir package features defaultFeatures;
          lockFile = spec.lock;
          cargoDeps = if spec.lock == null then null else cargoDeps.${spec.lock};
          bins = spec.bins;
          libraries = spec.libs;
          env = buildEnv // spec.env or { };
        }
        // args
      )
    );

  # Only what some bundle or image installs from is built.
  crates = lib.mapAttrs (name: spec: build name spec { }) (
    lib.filterAttrs (_: spec: spec.bins != [ ] || spec.libs != [ ]) specs
  );

  # Package an executable built elsewhere with its recipe's metadata and
  # resources, as the recipe's own build would have.
  app =
    slug: recipe: exec:
    let
      python = pkgs.python3.withPackages (ps: [ ps.tomli-w ]);
    in
    pkgs.runCommand "${slug}-${arch}.app" { nativeBuildInputs = [ sdk python ]; } ''
      cp -R ${src}/${dirOf recipe} recipe
      chmod -R u+w recipe
      cp ${exec} recipe/.scarlet-prebuilt
      python3 - recipe/${baseNameOf recipe} <<'EOF'
      import sys, tomllib, tomli_w
      path = sys.argv[1]
      with open(path, "rb") as f:
          recipe = tomllib.load(f)
      recipe["build"] = {"kind": "prebuilt", "source": ".scarlet-prebuilt"}
      with open(path, "wb") as f:
          tomli_w.dump(recipe, f)
      EOF
      mkdir -p $out
      cargo-scarlet app build --source recipe --target ${triple} --release \
        --output $out/${slug}.app
    '';

  # Storage's script recipe linked with its own flags and a link-only seed.
  storage =
    build "storage" (specs.scarlet-std-bin // { bins = [ "storage" ]; libs = [ ]; })
      {
        rustcArgs = lib.concatStringsSep " " [
          "-C link-arg=-pie -C link-arg=--dynamic-linker=/bin/scarlet-ld"
          "-C link-arg=--export-dynamic -C link-arg=--as-needed"
          ''-C "link-arg=$TMPDIR/storage-seed/libstorage_link_seed.so"''
          "-C link-arg=--unresolved-symbols=ignore-all"
          "-C link-arg=-z -C link-arg=now"
        ];
        preBuild = ''
          python3 ${src}/user/std-bin/src/storage/native-link.py seed ${triple} \
            "$TMPDIR/storage-seed/libstorage_link_seed.so"
        '';
        postInstall = ''
          python3 ${src}/user/std-bin/src/storage/native-link.py audit ${triple} "$out/bin/storage"
        '';
      };

  # The app bundle of a recipe, a path of this repository. A recipe that
  # builds with Cargo names its package, which nix/crates.nix describes.
  recipeOf = recipe: lib.importTOML "${src}/${recipe}";
  appOf =
    recipe:
    let
      parsed = recipeOf recipe;
      inherit (parsed.app) slug;
    in
    "${
      if parsed.build.kind == "cargo" then
        app slug recipe "${crates.${parsed.build.package}}/bin/${parsed.build.bin}"
      else if slug == "storage" then
        app slug recipe "${storage}/bin/storage"
      else
        throw "no Nix build for the ${slug} app recipe (${parsed.build.kind})"
    }/${slug}.app";

  skkDictionary = pkgs.runCommand "SKK-JISYO.L" { nativeBuildInputs = [ pkgs.libiconv ]; } ''
    iconv -f EUC-JP -t UTF-8 ${
      pkgs.fetchurl {
        url = "https://raw.githubusercontent.com/skk-dev/dict/0a164e6b990c5eb5b59eb7d8789f08865dc2f644/SKK-JISYO.L";
        hash = hashes.skkDictionary;
      }
    } > $out
  '';

  files = {
    caCertificates = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
    skkDictionary = skkDictionary;
    # The Vulkan runtime's own files. The Vulkan-Loader project installs
    # libvulkan.so.1, its libvulkan.so link and the licenses of what it links.
    vulkanRuntime = "${src}/user/lib/scarlet-vulkan/files";
    # The upstream static Firecracker release binary, for the microvm project.
    firecracker = pkgs.runCommand "firecracker-1.15.1-aarch64" { } ''
      tar -xzf ${
        pkgs.fetchurl {
          url = "https://github.com/firecracker-microvm/firecracker/releases/download/v1.15.1/firecracker-v1.15.1-aarch64.tgz";
          hash = "sha256-AGVKwecCoidEEh6p8QpPeS69fDp0TLpYffrJ/LebQaU=";
        }
      }
      install -m755 release-v1.15.1-aarch64/firecracker-v1.15.1-aarch64 $out
    '';
  };
in
{
  inherit crates files recipeOf appOf;
}
