"""Verify the Desktop distribution and its signed Simulator package.

    verify_package.py [APP [INPUTS]]

APP defaults to the last release Simulator package, and INPUTS to what the
flake's scarlet-ios-inputs-aarch64-user-ios-desktop output packaged into it
(SCARLET_IOS_INPUTS when set).
"""

import hashlib
import os
import plistlib
from pathlib import Path
import subprocess
import sys


def digest(path):
    with path.open("rb") as source:
        return hashlib.file_digest(source, "sha256").hexdigest()


def verify(app, inputs):
    with (app / "Info.plist").open("rb") as source:
        info = plistlib.load(source)
        if info.get("ScarletDefaultDisplay") is not True:
            raise ValueError("Desktop must set boolean ScarletDefaultDisplay=true")
        if info.get("CFBundleDisplayName") != "Scarlet Desktop":
            raise ValueError("Desktop must have the Home screen label Scarlet Desktop")
    located = {}
    for line in (inputs / "paths").read_text().splitlines():
        value, path = line.split(" ", 1)
        located[path] = value
    for name in ("sws", "scarlet-seat", "scarlet-desktop", "scarlet-shell", "terminal"):
        if f"rootfs/bin/{name}" not in located:
            raise ValueError(f"Missing stock Desktop entrypoint: {name}")
    catalog = (inputs / "catalog").read_bytes().split(b"\0")[:-1]
    registered = set((app / "guest-images").read_text().splitlines())
    expected = {f"ScarletImage{value.decode()}" for value in catalog[1::3]}
    if registered != expected | {"ScarletGuest"}:
        raise ValueError("Packaged catalog does not match the images' ELF objects")
    driver = located.get("rootfs/lib/sgfx/libsgfx_hosted.so")
    hosted_name = f"ScarletImage{driver}"
    if driver is None or hosted_name not in expected:
        raise ValueError("Hosted SGFX DSO is absent from the trusted catalog")
    for name in registered:
        if not (app / "Frameworks" / f"{name}.framework" / name).is_file():
            raise ValueError(f"Missing framework: {name}")
    for image, bundled in (("initramfs", "initramfs.cpio"), ("rootfs", "root.ext2")):
        if digest(inputs / bundled) != digest(app / bundled):
            raise ValueError(f"Packaged {image} differs from the Nix-built image")
    subprocess.run(["codesign", "--verify", "--deep", "--strict", app], check=True)
    print(f"PASS: stock Desktop, hosted SGFX, {len(expected)} catalog objects, images and signatures")
    print(f"Hosted SGFX framework: {hosted_name}")


def default_inputs(project):
    if "SCARLET_IOS_INPUTS" in os.environ:
        return os.environ["SCARLET_IOS_INPUTS"]
    repository = project.parents[1]
    return subprocess.check_output([
        "nix", "build", "--no-link", "--print-out-paths",
        f"{repository}#scarlet-ios-inputs-{project.name}",
    ], text=True).strip()


if __name__ == "__main__":
    project = Path(__file__).resolve().parents[1]
    app = Path(sys.argv[1]) if len(sys.argv) > 1 else Path(
        (project / ".scarlet/images/iphonesimulator-release.app-path").read_text().strip()
    )
    inputs = Path(sys.argv[2]) if len(sys.argv) > 2 else Path(default_inputs(project))
    verify(app, inputs)
