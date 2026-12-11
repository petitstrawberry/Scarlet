#!/bin/sh
set -eu

project=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
repository=$(CDPATH= cd -- "$project/../.." && pwd)

# The kernel and the images are outputs of the repository flake.
# SCARLET_KERNEL names another build of the BSP, such as one Cargo built in
# place; SCARLET_IMAGES names an already built image output.
kernel=${SCARLET_KERNEL:-$(nix build --no-link --print-out-paths \
    "$repository#scarlet-kernel-aarch64-user-macos-full")/kernel.elf}
images=${SCARLET_IMAGES:-$(nix build --no-link --print-out-paths \
    "$repository#scarlet-image-aarch64-user-macos-full")}

# The guest writes to its root filesystem, so it boots a copy outside the
# store. The copy is kept across boots; remove it to start from a new one.
root=${SCARLET_ROOT_DISK:-$project/.scarlet/images/rootfs-aarch64-full.ext2}
if [ ! -e "$root" ]; then
    mkdir -p "$(dirname -- "$root")"
    # The dev shell's GNU cp lacks Darwin's clone option.
    /bin/cp -c "$images/rootfs-aarch64-full.ext2" "$root" 2>/dev/null ||
        cp "$images/rootfs-aarch64-full.ext2" "$root"
    chmod u+w "$root"
fi

# After `--`, a command to run in place of a login: the instance exits with
# its status (stemd's job mode).
if [ "${1:-}" = "--" ]; then
    exec "$kernel" "$images/initramfs-aarch64-full.cpio" "$root" "$@"
fi
exec "$kernel" "$@" "$images/initramfs-aarch64-full.cpio" "$root"
