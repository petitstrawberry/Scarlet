#!/bin/sh
# Writes the upstream Firecracker aarch64 release binary to $1, verified by
# the release archive's SHA-256. The Nix build fetches the same archive
# (`firecracker` in nix/artifacts.nix); keep the version and hash in step.
set -eu

out="$1"
version=1.15.1
archive_sha256=00654ac1e702a22744121ea9f10a4f792ebd7c3a744cba587dfac9fcb79b41a5
url="https://github.com/firecracker-microvm/firecracker/releases/download/v${version}/firecracker-v${version}-aarch64.tgz"

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT HUP INT TERM

curl -fsSL "$url" -o "$work/firecracker.tgz"
if command -v sha256sum >/dev/null 2>&1; then
    actual="$(sha256sum "$work/firecracker.tgz" | cut -d' ' -f1)"
else
    actual="$(shasum -a 256 "$work/firecracker.tgz" | cut -d' ' -f1)"
fi
if [ "$actual" != "$archive_sha256" ]; then
    echo "fetch_firecracker: checksum mismatch for $url" >&2
    exit 1
fi

tar -xzf "$work/firecracker.tgz" -C "$work"
mkdir -p "$(dirname "$out")"
cp "$work/release-v${version}-aarch64/firecracker-v${version}-aarch64" "$out"
chmod 755 "$out"
