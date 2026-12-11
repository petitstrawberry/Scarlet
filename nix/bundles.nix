# The bundles of this repository and the images of its projects, as the layer
# lists scarlet-sdk's lib.mkImages composes.
#
# A bundle is `<directory>/bundle.nix`, a function from the scope `s` below to
# a list of layers; a project's images are `projects/<name>/images.nix`, a
# function from the same scope to its image sections. Neither says how
# anything is built: a layer names what it installs (`s.bin "userprogram" "sh"
# "/bin/sh"`), and every binary some bundle or image installs from a package
# is built in that package's one derivation.
{
  pkgs,
  root,
  # Builds nix/userspace.nix for the binaries and libraries asked of it.
  userspace,
  # The tracked files bundles and projects install as they are.
  src,
  arch,
  # Paths other projects publish for this architecture, by `<repo>/<path>`.
  published,
  # Projects whose images share this architecture's userspace builds.
  projects,
  # Files those images install beyond the userspace's, as `s.files.<name>`.
  files ? { },
  # Files of the checkout that git does not track, which `src` leaves out
  # (flake input `local`).
  local,
}:
let
  inherit (pkgs) lib;

  directories = {
    scarlet-vulkan = "user/lib/scarlet-vulkan";
  }
  // lib.mapAttrs (name: _: "bundles/${name}") (
    lib.filterAttrs (name: kind: kind == "directory" && builtins.pathExists (root + "/bundles/${name}/bundle.nix")) (
      builtins.readDir (root + "/bundles")
    )
  );

  # A layer installing something a package builds carries what to build, so
  # the packages' outputs can be decided before any of them is evaluated.
  built = userspace wanted;
  from =
    output: file: crate: name: to: {
      kind = "copy";
      source = "${built.crates.${crate} or (throw "nix/crates.nix has no package ${crate}")}/${file name}";
      inherit to;
      _build = { inherit crate; ${output} = name; };
    };

  scope = {
    inherit arch pkgs;
    files = built.files // files;
    # The layers, on the architectures named; nothing on the others.
    only = arches: layers: lib.optionals (lib.elem arch arches) (lib.toList layers);
    bin = from "bin" (name: "bin/${name}");
    lib = from "lib" (name: "lib/lib${name}.so");
    # The app bundle of a recipe of this repository.
    app =
      recipe: to:
      let
        inherit (built.recipeOf recipe) build;
      in
      {
        kind = "copy";
        source = built.appOf recipe;
        inherit to;
      }
      // lib.optionalAttrs (build.kind == "cargo") { _build = { crate = build.package; bin = build.bin; }; };
    # What another project publishes for Scarlet.
    published = name: to: {
      kind = "copy";
      source = published.${name} or (throw "no project publishes ${name} for ${arch}");
      inherit to;
    };
    # An archive named with `{arch}` in its URL and destination, and a hash
    # for each architecture it is published for.
    archive =
      layer:
      let
        expand = builtins.replaceStrings [ "{arch}" ] [ arch ];
      in
      layer
      // {
        kind = "archive";
        url = expand layer.url;
        to = expand layer.to;
        sha256 =
          if builtins.isAttrs layer.sha256 then
            layer.sha256.${arch} or (throw "${layer.url} has no ${arch} hash")
          else
            layer.sha256;
      };
    # The directory of the untracked files at `path`, copied to `to`; nothing
    # when those files hold none.
    local =
      path: to:
      lib.optional (builtins.pathExists "${local}/${path}") {
        kind = "copy";
        source = "${local}/${path}";
        inherit to;
      };
    bundles = lib.mapAttrs (_: directory: load "${directory}/bundle.nix" directory) directories;
  };
  load = file: directory: import (root + "/${file}") (scope // { here = "${src}/${directory}"; });

  imagesOf = project: load "projects/${project}/images.nix" "projects/${project}";

  # Everything installed from a package, wherever it is installed.
  layers =
    lib.flatten (lib.attrValues scope.bundles)
    ++ lib.concatMap (project: lib.concatMap (image: lib.flatten (image.layers or [ ])) (lib.attrValues (imagesOf project))) projects;
  wanted = lib.foldl' (
    seen: layer:
    let
      inherit (layer._build) crate;
      had = seen.${crate} or { bins = [ ]; libs = [ ]; };
    in
    seen
    // {
      ${crate} = {
        bins = lib.unique (had.bins ++ lib.optional (layer._build ? bin) layer._build.bin);
        libs = lib.unique (had.libs ++ lib.optional (layer._build ? lib) layer._build.lib);
      };
    }
  ) { } (lib.filter (layer: layer ? _build) layers);

  plain = layers: map (layer: removeAttrs layer [ "_build" ]) (lib.flatten layers);
in
{
  inherit built;
  # Each bundle as plain layers, for mkImages here or in another project.
  bundles = lib.mapAttrs (_: plain) scope.bundles;
  images = project: lib.mapAttrs (_: image: image // lib.optionalAttrs (image ? layers) { layers = plain image.layers; }) (imagesOf project);
}
