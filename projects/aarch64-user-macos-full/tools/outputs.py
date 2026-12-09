"""The Nix-built kernel and images that this project's tools run.

SCARLET_KERNEL and SCARLET_IMAGES name other builds, as for run_macos.sh.
"""

import os
import subprocess
from pathlib import Path

PROJECT = Path(__file__).resolve().parents[1]
REPOSITORY = PROJECT.parents[1]
# Writable copies of the images live here, outside the store.
WORK = PROJECT / ".scarlet/images"


def _build(output: str) -> Path:
    path = subprocess.run(
        ["nix", "build", "--no-link", "--print-out-paths", f"{REPOSITORY}#{output}"],
        check=True, stdout=subprocess.PIPE, text=True,
    ).stdout.strip()
    return Path(path)


def kernel() -> Path:
    if "SCARLET_KERNEL" in os.environ:
        return Path(os.environ["SCARLET_KERNEL"])
    return _build("scarlet-kernel-aarch64-user-macos-full") / "kernel.elf"


def images() -> Path:
    if "SCARLET_IMAGES" in os.environ:
        return Path(os.environ["SCARLET_IMAGES"])
    return _build("scarlet-image-aarch64-user-macos-full")


def initramfs_file(name: str) -> bytes:
    """The contents of one file of the initramfs, a newc archive."""
    data = (images() / "initramfs-aarch64-full.cpio").read_bytes()
    offset = 0
    while data[offset:offset + 6] == b"070701":
        fields = [int(data[offset + 6 + 8 * i:offset + 14 + 8 * i], 16) for i in range(13)]
        size, name_size = fields[6], fields[11]
        start = offset + 110
        path = data[start:start + name_size - 1].decode()
        body = (start + name_size + 3) & ~3
        if path == "TRAILER!!!":
            break
        if path.removeprefix("./").removeprefix("/") == name.removeprefix("/"):
            return data[body:body + size]
        offset = (body + size + 3) & ~3
    raise FileNotFoundError(f"{name} is not in the initramfs")
