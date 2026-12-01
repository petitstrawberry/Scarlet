# Scarlet userspace artifacts for one architecture, built by Nix instead of
# legacy `kind = "cargo"`, `kind = "script"` and `kind = "app"` layers.
#
# nix/artifacts-<arch>.json (tools/artifacts/generate.py) lists what the
# artifact bundles need. Only this repository's software is built here.
# Software of other repositories is an `input:external/...` artifact that its
# project publishes; the caller supplies those in `external`.
#
# `bindings` maps every `input:` identity and archive URL the bundles use to a
# store path, for scarlet-sdk's lib.mkImage.
{
  pkgs,
  sdk,
  # scarlet-rust-nix: the toolchain and its Cargo builder.
  rustNix,
  # Tracked .cargo and user trees of this repository.
  src,
  arch,
  # Environment of the dev shell that build scripts read.
  buildEnv,
  llvmSource,
  # Paths for `input:external/...` identities.
  external ? { },
}:
let
  inherit (pkgs) lib;
  manifest = lib.importJSON ./artifacts-${arch}.json;
  hashes = import ./artifact-hashes.nix;
  triple =
    {
      aarch64 = "aarch64-unknown-scarlet";
      riscv64 = "riscv64gc-unknown-scarlet";
      riscv32 = "riscv32gc-unknown-scarlet";
    }
    .${arch};

  # One set of offline sources per lock file, shared by the groups built from
  # it. The ring fork generates its C headers only in a Git checkout, which a
  # vendored Git source no longer is; restore the marker its checkout had.
  cargoDeps = lib.genAttrs (lib.unique (lib.remove null (lib.mapAttrsToList (_: spec: spec.lock) manifest.groups))) (
    lock:
    rustNix.lib.vendorCargoDeps {
      inherit pkgs;
      name = lib.strings.sanitizeDerivationName "scarlet-${dirOf lock}";
      lockFile = "${src}/${lock}";
      hash = hashes.locks.${lock} or (lib.warn "no vendor hash for ${lock}" lib.fakeHash);
      fixup = ''
        for ring in $vendor/source-git-*/ring-*; do touch "$ring/.git"; done
      '';
    }
  );

  # Cargo flags of this repository's userspace, as its `[userspace]
  # cargo-config` set them. The toolchain's target definition supplies the
  # interpreter and the resident loader's imports.
  userspaceConfig = pkgs.writeText "scarlet-userspace.toml" ''
    [target.${triple}]
    rustflags = ${builtins.toJSON (lib.optional (arch != "riscv32") "-Zdefault-visibility=hidden")}
  '';

  build =
    name: spec: args:
    rustNix.lib.buildRustPackage (
      {
        inherit pkgs src;
        name = "${lib.strings.sanitizeDerivationName name}-${arch}";
        target = triple;
        inherit (spec) dir package features defaultFeatures;
        lockFile = spec.lock;
        cargoDeps = if spec.lock == null then null else cargoDeps.${spec.lock};
        bins = spec.bins;
        libraries = spec.libs;
        cargoConfigs = [ userspaceConfig ];
        env = buildEnv;
      }
      // args
    );

  groups = lib.mapAttrs (name: spec: build name spec { }) manifest.groups;

  # Package an executable built elsewhere with its recipe's metadata and
  # resources, as the recipe's own build would have.
  app =
    slug: spec: exec:
    let
      python = pkgs.python3.withPackages (ps: [ ps.tomli-w ]);
    in
    pkgs.runCommand "${slug}-${arch}.app" { nativeBuildInputs = [ sdk python ]; } ''
      cp -R ${src}/${dirOf spec.recipe} recipe
      chmod -R u+w recipe
      cp ${exec} recipe/.scarlet-prebuilt
      python3 - recipe/${baseNameOf spec.recipe} <<'EOF'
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
    build "storage" (manifest.groups.scarlet-std-bin // { bins = [ "storage" ]; libs = [ ]; })
      {
        cargoConfigs = [ ];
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

  apps = lib.mapAttrs (
    slug: spec:
    if spec ? exec then
      app slug spec (binding spec.exec)
    else if slug == "storage" then
      app slug spec "${storage}/bin/storage"
    else
      throw "no Nix build for the ${slug} app recipe (${spec.build})"
  ) manifest.apps;

  skkDictionary = pkgs.runCommand "SKK-JISYO.L" { nativeBuildInputs = [ pkgs.libiconv ]; } ''
    iconv -f EUC-JP -t UTF-8 ${
      pkgs.fetchurl {
        url = "https://raw.githubusercontent.com/skk-dev/dict/0a164e6b990c5eb5b59eb7d8789f08865dc2f644/SKK-JISYO.L";
        hash = hashes.skkDictionary;
      }
    } > $out
  '';

  scripts = {
    ca-certificates = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
    skk-dictionary = skkDictionary;
    # user/lib/scarlet-vulkan/install-runtime.sh, minus the loader. The
    # external Vulkan-Loader artifact installs libvulkan.so.1 together with its
    # libvulkan.so link, so neither can exist without the other.
    vulkan-runtime = pkgs.runCommand "scarlet-vulkan-runtime" { } ''
      cp -R ${src}/user/lib/scarlet-vulkan/files $out
      chmod -R u+w $out
      mkdir -p $out/share/licenses/LLVM
      cp ${llvmSource}/LICENSE.TXT $out/share/licenses/LLVM/LICENSE.TXT
    '';
  };

  # Archive layers name their URL and SHA-256; composition reads them offline.
  archives = lib.mapAttrs (
    url: sha256:
    pkgs.fetchurl {
      inherit url sha256;
    }
  ) manifest.archives;

  # The output path of one `input:` identity.
  binding =
    identity:
    let
      name = lib.removePrefix "input:" identity;
      parts = lib.splitString "/" name;
      group = builtins.head parts;
      file = lib.concatStringsSep "/" (builtins.tail parts);
    in
    if lib.hasPrefix "app/" name then
      "${apps.${lib.removeSuffix ".app" file}}/${file}"
    else if groups ? ${group} then
      "${groups.${group}}/${if lib.hasPrefix "lib" file && lib.hasSuffix ".so" file then "lib" else "bin"}/${file}"
    else
      scripts.${name} or (throw "no Nix build for ${identity}");

  identities =
    lib.concatLists (
      lib.mapAttrsToList (
        name: spec:
        map (bin: "input:${name}/${bin}") spec.bins ++ map (lib: "input:${name}/lib${lib}.so") spec.libs
      ) manifest.groups
    )
    ++ map (slug: "input:app/${slug}.app") (builtins.attrNames manifest.apps)
    ++ map (name: "input:${name}") manifest.scripts;
in
{
  inherit groups apps scripts archives;
  # Identities other projects publish, for which `external` has no path yet.
  missing = builtins.filter (identity: !(external ? ${identity})) (builtins.attrNames manifest.external);
  bindings =
    lib.genAttrs identities binding
    // archives
    // lib.filterAttrs (identity: _: manifest.external ? ${identity}) external;
}
