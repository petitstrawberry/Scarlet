#!/bin/sh
set -eu

if [ "$(uname -s)" != Linux ] || [ "$(uname -m)" != aarch64 ] ||
    [ "$(getconf PAGE_SIZE)" != 4096 ]; then
    echo "scarlet: this console project requires AArch64 Linux with 4096-byte pages" >&2
    exit 1
fi

project=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
repository=$(CDPATH= cd -- "$project/../.." && pwd)

# The BSP is a Linux program that `cargo scarlet build` compiles in place;
# SCARLET_KERNEL names another build of it. The images are an output of the
# repository flake; SCARLET_IMAGES names an already built one.
profile=debug
if [ "${SCARLET_RELEASE:-0}" = 1 ]; then
    profile=release
fi
# cargo-scarlet runs Cargo with the BSP as its working directory.
target_dir=${CARGO_TARGET_DIR:-target}
case "$target_dir" in
    /*) ;;
    *) target_dir="$project/bsp/$target_dir" ;;
esac
kernel=${SCARLET_KERNEL:-$target_dir/aarch64-unknown-linux-gnu/$profile/scarlet}
images=${SCARLET_IMAGES:-$(nix build --no-link --print-out-paths \
    "$repository#scarlet-image-aarch64-user-linux-minimum")}

# The guest writes to its root filesystem, so it boots a copy outside the
# store. The copy is kept across boots; remove it to start from a new one.
root=${SCARLET_ROOT_DISK:-$project/.scarlet/images/rootfs-aarch64-user-linux-minimum.ext2}
if [ ! -e "$root" ]; then
    mkdir -p "$(dirname -- "$root")"
    cp "$images/rootfs-aarch64-user-linux-minimum.ext2" "$root"
    chmod u+w "$root"
fi

exec "$kernel" "$@" "$images/initramfs-aarch64-user-linux-minimum.cpio" "$root"
