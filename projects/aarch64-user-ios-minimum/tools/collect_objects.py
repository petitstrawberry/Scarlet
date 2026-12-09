"""Unpack a newc initramfs, or collect the ELF objects a catalog selects.

    collect_objects.py unpack ARCHIVE DIRECTORY
    collect_objects.py collect CATALOG OUTPUT

`collect` copies each object of catalog_objects.py's output into
OUTPUT/objects by its digest, writes OUTPUT/catalog naming the copies, and
lists in OUTPUT/paths where each object was in the images, as
`<digest> <image>/<path>` lines (relative to the catalog's directory).
"""

import os
from pathlib import Path
import shutil
import stat
import sys


def unpack(archive, directory):
    data = Path(archive).read_bytes()
    directory = Path(directory)
    offset = 0
    while data[offset:offset + 6] == b"070701":
        fields = [int(data[offset + 6 + 8 * i:offset + 14 + 8 * i], 16) for i in range(13)]
        mode, size, name_size = fields[1], fields[6], fields[11]
        start = offset + 110
        name = data[start:start + name_size - 1].decode()
        body = (start + name_size + 3) & ~3
        offset = (body + size + 3) & ~3
        if name == "TRAILER!!!":
            return
        path = directory / name.removeprefix("./").lstrip("/")
        if name in (".", "./", "/") or path == directory:
            continue
        content = data[body:body + size]
        if stat.S_ISDIR(mode):
            path.mkdir(parents=True, exist_ok=True)
        elif stat.S_ISREG(mode):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_bytes(content)
            path.chmod(stat.S_IMODE(mode) | 0o200)
        elif stat.S_ISLNK(mode):
            path.parent.mkdir(parents=True, exist_ok=True)
            os.symlink(content.decode(), path)
    raise ValueError(f"{archive} is not a complete newc archive")


def collect(catalog, output):
    fields = Path(catalog).read_bytes().split(b"\0")[:-1]
    output = Path(output)
    (output / "objects").mkdir(parents=True, exist_ok=True)
    base = Path(catalog).resolve().parent
    with (output / "catalog").open("wb") as out, (output / "paths").open("w") as paths:
        for mode, digest, source in zip(fields[0::3], fields[1::3], fields[2::3]):
            target = output / "objects" / os.fsdecode(digest)
            shutil.copyfile(os.fsdecode(source), target)
            for field in (mode, digest, os.fsencode(target)):
                out.write(field + b"\0")
            location = Path(os.fsdecode(source)).resolve().relative_to(base / "staging")
            paths.write(f"{os.fsdecode(digest)} {location.as_posix()}\n")


if __name__ == "__main__":
    command, *arguments = sys.argv[1:]
    {"unpack": unpack, "collect": collect}[command](*arguments)
