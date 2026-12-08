#!/usr/bin/env python3
"""Derive artifact bundles and project images from legacy bundles.

Legacy bundles build userspace with `kind = "cargo"`, `kind = "script"` and
`kind = "app"` layers, which `cargo scarlet compose` rejects. For each image
bundle this writes `artifact-<arch>.toml` beside it, in which those layers
are `copy` layers of `input:` artifacts, and nix/artifacts-<arch>.json, which
tells nix/artifacts.nix what to build.

Only this repository's software is built here. Software from other
repositories (Git bundles and Git Cargo sources) is an external artifact,
`input:external/...`, which its own project publishes; this script never
reads those repositories, so Scarlet need not know how they build.

While the legacy builders remain, bundle.toml stays the definition: edit it
and rerun this script.

    python3 tools/artifacts/generate.py [--arch aarch64] [--project MANIFEST]... [BUNDLE...]

A project manifest becomes projects/<name>/artifact-<arch>/scarlet.toml, an
image-only project for `cargo scarlet compose`.
"""
import argparse
import json
import os
import posixpath
import subprocess
import sys
import tomllib

ROOT = os.path.normpath(os.path.join(os.path.dirname(__file__), "../.."))

# Script layers of this repository and the artifact that replaces each.
SCRIPTS = {
    "tools/install-ca-certificates.sh": "ca-certificates",
    "bundles/desktop/tools/fetch_skk_dictionary.sh": "skk-dictionary",
    "user/lib/scarlet-vulkan/install-runtime.sh": "vulkan-runtime",
    "projects/aarch64-limine-microvm/tools/fetch_firecracker.sh": "firecracker",
}


def repo_name(url):
    return url.rstrip("/").split("/")[-1].removesuffix(".git")


def read(path):
    with open(os.path.join(ROOT, path), "rb") as f:
        return tomllib.load(f)


def tracked(path):
    return (
        subprocess.run(
            ["git", "-C", ROOT, "ls-files", "--error-unmatch", path], capture_output=True
        ).returncode
        == 0
    )


def toml_value(value):
    if isinstance(value, str):
        return json.dumps(value)
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, list):
        return "[" + ", ".join(toml_value(v) for v in value) + "]"
    if isinstance(value, dict):
        return "{ " + ", ".join(f"{k} = {toml_value(v)}" for k, v in value.items()) + " }"
    raise TypeError(value)


def layers_text(prefix, layers):
    return "".join(
        f"\n[[{prefix}]]\n" + "".join(f"{k} = {toml_value(v)}\n" for k, v in layer.items())
        for layer in layers
    )


class Generator:
    def __init__(self, arch):
        self.arch = arch
        self.groups = {}
        self.apps = {}
        self.scripts = set()
        self.external = {}
        self.archives = {}
        self.outputs = {}
        self.converted = {}

    def external_input(self, spec, *parts):
        """An artifact another repository publishes for this layer."""
        repo = repo_name(spec["git"])
        identity = "input:external/" + "/".join([repo, *(p for p in parts if p)])
        self.external[identity] = {"git": spec["git"], "rev": spec["rev"]}
        return identity

    def needs_conversion(self, path):
        for layer in read(path).get("layers", []):
            kind = layer["kind"]
            if kind in ("cargo", "script", "app"):
                return True
            if kind == "bundle":
                if "path" not in layer or self.needs_conversion(self.child(path, layer)):
                    return True
        return False

    def scan(self, path):
        """Record the archives of a bundle composed as it is."""
        for layer in read(path).get("layers", []):
            arches = layer.get("architectures")
            if arches and self.arch not in arches:
                continue
            if layer["kind"] == "archive":
                self.archive(layer)
            elif layer["kind"] == "bundle":
                self.scan(self.child(path, layer))

    def child(self, path, layer):
        return posixpath.normpath(
            posixpath.join(posixpath.dirname(path), layer["path"].replace("{arch}", self.arch))
        )

    def convert(self, path):
        """Return the repository path of the bundle to compose instead."""
        if path in self.converted:
            return self.converted[path]
        if not self.needs_conversion(path):
            self.converted[path] = path
            self.scan(path)
            return path
        output = posixpath.join(posixpath.dirname(path), f"artifact-{self.arch}.toml")
        self.converted[path] = output
        layers = []
        for layer in read(path).get("layers", []):
            arches = layer.get("architectures")
            if arches and self.arch not in arches:
                continue
            layers.extend(self.layer(posixpath.dirname(path), output, layer))
        self.outputs[output] = (
            f"# Generated from {path} by tools/artifacts/generate.py for {self.arch}.\n"
            "# Do not edit: change the legacy bundle and regenerate.\n"
            + layers_text("layers", layers)
        )
        return output

    def relative(self, output, path):
        return posixpath.relpath(path, posixpath.dirname(output))

    def layer(self, directory, output, layer):
        kind = layer["kind"]
        if kind == "bundle":
            if "path" not in layer:
                # The tree the remote bundle stages, published by its project.
                spec = layer["source"]
                subdir = layer.get("bundle") or layer.get("subdir", "")
                subdir = posixpath.dirname(subdir) if subdir.endswith(".toml") else subdir
                return [{"kind": "copy", "source": self.external_input(spec, subdir), "to": "/"}]
            target = self.child(posixpath.join(directory, "bundle.toml"), layer)
            converted = self.convert(target)
            if converted == target and "{arch}" in layer["path"]:
                path = posixpath.join(directory, layer["path"])
            else:
                path = converted
            return [{"kind": "bundle", "path": self.relative(output, path)}]
        if kind == "copy":
            file = posixpath.normpath(posixpath.join(directory, layer["source"]))
            return [dict(layer, source=self.relative(output, file))]
        if kind == "archive":
            self.archive(layer)
            return [dict(layer)]
        if kind == "image":
            return [dict(layer)]
        if kind == "cargo":
            return [{"kind": "copy", "source": self.cargo(directory, layer), "to": layer["to"]}]
        if kind == "script":
            script = posixpath.normpath(posixpath.join(directory, layer["source"]))
            if script not in SCRIPTS:
                sys.exit(f"no artifact for script layer {script}; add it to SCRIPTS")
            self.scripts.add(SCRIPTS[script])
            return [{"kind": "copy", "source": f"input:{SCRIPTS[script]}", "to": layer["to"]}]
        if kind == "app":
            return [{"kind": "copy", "source": self.app(directory, layer), "to": layer["to"]}]
        sys.exit(f"unsupported layer kind {kind}")

    def archive(self, layer):
        url = layer["url"].replace("{arch}", self.arch)
        sha256 = layer["sha256"]
        if isinstance(sha256, dict):
            sha256 = sha256[self.arch]
        self.archives[url] = sha256.removeprefix("sha256:")

    def app(self, directory, layer):
        recipe = posixpath.normpath(posixpath.join(directory, layer["source"]))
        parsed = read(recipe)
        app, build = parsed["app"], parsed["build"]
        spec = {"recipe": recipe}
        if build["kind"] == "cargo":
            # The recipe's own Cargo build becomes an ordinary artifact.
            spec["exec"] = self.cargo(
                posixpath.dirname(recipe), dict(build, source=build.get("source", "."))
            )
        else:
            spec["build"] = build["kind"]
        self.apps[app["slug"]] = spec
        return f"input:app/{app['slug']}.app"

    def cargo(self, directory, layer):
        spec = layer["source"]
        artifact = layer.get("bin") or f"lib{layer['lib']}.so"
        if isinstance(spec, dict):
            return self.external_input(spec, layer.get("subdir"), artifact)
        crate = posixpath.normpath(posixpath.join(directory, spec))
        manifest = read(posixpath.join(crate, "Cargo.toml"))
        package = layer.get("package") or manifest["package"]["name"]
        workspace = manifest.get("package", {}).get("workspace")
        lock_dir = posixpath.normpath(posixpath.join(crate, workspace)) if workspace else crate
        # A crate without a tracked lock (path dependencies only) has none.
        lock = posixpath.join(lock_dir, "Cargo.lock")
        lock = lock if tracked(lock) else None
        features = sorted(layer.get("features", []))
        default = layer.get("default-features", True)
        name = package
        if features or not default:
            name += "+" + "+".join(features + ([] if default else ["no-default"]))
        group = self.groups.setdefault(
            name,
            dict(
                dir=crate,
                lock=lock,
                package=package,
                bins=[],
                libs=[],
                features=features,
                defaultFeatures=default,
            ),
        )
        if group["dir"] != crate:
            sys.exit(f"artifact group {name} built from two directories")
        key, value = ("bins", layer["bin"]) if "bin" in layer else ("libs", layer["lib"])
        if value not in group[key]:
            group[key].append(value)
        return f"input:{name}/{artifact}"

    def project(self, manifest_path):
        """Convert a project's image declarations; other sections are dropped."""
        manifest = read(manifest_path)
        directory = posixpath.dirname(manifest_path)
        output = posixpath.join(directory, f"artifact-{self.arch}", "scarlet.toml")
        text = (
            f"# Generated from {manifest_path} by tools/artifacts/generate.py for {self.arch}.\n"
            "# Do not edit: change the legacy project and regenerate.\n"
            f"schema_version = {manifest['schema_version']}\n\n"
            f"[project]\nname = {toml_value(manifest['project']['name'])}\n"
        )
        for name, image in manifest.get("images", {}).items():
            text += f"\n[images.{name}]\n"
            for key, value in image.items():
                if key not in ("layers", "partitions", "users"):
                    text += f"{key} = {toml_value(value)}\n"
            users = []
            for user in image.get("users", []):
                user = dict(user)
                if "password-hash-file" in user:
                    user["password-hash-file"] = self.relative(
                        output, posixpath.join(directory, user["password-hash-file"])
                    )
                users.append(user)
            layers = []
            for layer in image.get("layers", []):
                arches = layer.get("architectures")
                if not arches or self.arch in arches:
                    layers.extend(self.layer(directory, output, layer))
            text += layers_text(f"images.{name}.users", users)
            text += layers_text(f"images.{name}.layers", layers)
            text += layers_text(f"images.{name}.partitions", image.get("partitions", []))
        self.outputs[output] = text


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--arch", default="aarch64")
    parser.add_argument("--project", action="append", default=[])
    parser.add_argument("bundles", nargs="*")
    args = parser.parse_args()
    if not args.bundles and not args.project:
        parser.error("name the projects or bundles to convert; none would empty the manifest")
    generator = Generator(args.arch)
    for bundle in args.bundles:
        generator.convert(posixpath.normpath(bundle))
    for project in args.project:
        generator.project(posixpath.normpath(project))
    for path, text in generator.outputs.items():
        target = os.path.join(ROOT, path)
        os.makedirs(os.path.dirname(target), exist_ok=True)
        with open(target, "w") as f:
            f.write(text)
    manifest = {
        "arch": args.arch,
        "groups": dict(sorted(generator.groups.items())),
        "apps": dict(sorted(generator.apps.items())),
        "scripts": sorted(generator.scripts),
        "archives": dict(sorted(generator.archives.items())),
        "external": dict(sorted(generator.external.items())),
    }
    with open(os.path.join(ROOT, f"nix/artifacts-{args.arch}.json"), "w") as f:
        json.dump(manifest, f, indent=2)
        f.write("\n")


if __name__ == "__main__":
    main()
