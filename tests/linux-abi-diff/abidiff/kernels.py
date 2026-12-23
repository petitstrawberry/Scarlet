"""The two kernels under comparison: how each is obtained."""

import hashlib
import json
import os
from pathlib import Path
import shutil
import subprocess
import tarfile
import urllib.request

REPO = Path(__file__).resolve().parents[3]

# The reference is the kernel series that Scarlet's uname claims to be, so that
# a newer system call is not reported as missing.
REFERENCES = {
    "aarch64": {
        "url": "https://snapshot.debian.org/archive/debian/20251001T000000Z/pool/main/l/"
               "linux-signed-arm64/linux-image-6.1.0-40-cloud-arm64_6.1.153-1_arm64.deb",
        "sha256": "e92b5a89579b6f4993fe2313999fb53519276fb76488e01974806789ae713ea5",
        "member": "./boot/vmlinuz-6.1.0-40-cloud-arm64",
    },
}


def digest(path):
    with open(path, "rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def download(url, sha256, destination):
    """Fetch a pinned file once."""
    if destination.is_file() and digest(destination) == sha256:
        return destination
    destination.parent.mkdir(parents=True, exist_ok=True)
    partial = destination.with_name(destination.name + ".partial")
    with urllib.request.urlopen(url, timeout=120) as response, partial.open("wb") as output:
        shutil.copyfileobj(response, output)
    actual = digest(partial)
    if actual != sha256:
        partial.unlink()
        raise RuntimeError(f"{url}: sha256 is {actual}, expected {sha256}")
    partial.replace(destination)
    return destination


def deb_member(package, member):
    """One regular file of a Debian package."""
    data = Path(package).read_bytes()
    if data[:8] != b"!<arch>\n":
        raise RuntimeError(f"{package} is not a Debian package")
    offset = 8
    while offset < len(data):
        name = data[offset:offset + 16].decode().strip().rstrip("/")
        size = int(data[offset + 48:offset + 58])
        body = data[offset + 60:offset + 60 + size]
        offset += 60 + size + size % 2
        if name.startswith("data.tar"):
            import io
            with tarfile.open(fileobj=io.BytesIO(body)) as archive:
                return archive.extractfile(member).read()
    raise RuntimeError(f"{package} has no data archive")


def reference_kernel(arch, work, override=None):
    if override:
        return Path(override).resolve()
    reference = REFERENCES[arch]
    image = work / "linux" / f"Image-{arch}-{reference['sha256'][:12]}"
    if not image.is_file():
        package = download(reference["url"], reference["sha256"],
                           work / "linux" / reference["url"].rsplit("/", 1)[1])
        image.write_bytes(deb_member(package, reference["member"]))
    return image


def build_scarlet(arch, work, offline=False):
    """Build this checkout's kernel as a Linux boot Image, in its own BSP."""
    if arch != "aarch64":
        raise RuntimeError(f"no Linux boot BSP for {arch} in this repository")
    project = REPO / "projects/aarch64-linuxboot-full/bsp"
    output = work / f"kernel-{arch}"
    bsp = output / "bsp"
    (bsp / "src").mkdir(parents=True, exist_ok=True)
    features = ["network", "bluetooth", "wireless", "gpu", "usb", "graphics", "user-fpu",
                "user-vector", "linux-boot", "abi-linux", "abi-android", "abi-xv6"]
    files = {
        bsp / "Cargo.toml": f"""[package]
name = "scarlet-abi-diff-kernel"
version = "0.1.0"
edition = "2024"
[workspace]
[dependencies]
scarlet = {{ path = {json.dumps(str(REPO / 'kernel'))}, default-features = false, features = {json.dumps(features)} }}
[profile.dev]
opt-level = 3
panic = "abort"
""",
        bsp / "src/main.rs": """#![no_std]
#![no_main]
extern crate scarlet;
#[unsafe(link_section = ".scarlet_ksyms")]
#[used]
static KSYM_PLACEHOLDER: [u64; 1] = [0; 1];
""",
    }
    for path, text in files.items():
        if not path.is_file() or path.read_text() != text:
            path.write_text(text)
    target = project / "targets/aarch64-linuxboot-full-none-elf.json"
    script = project / "lds/aarch64_linux.ld"
    environment = os.environ | {
        "CARGO_TARGET_DIR": str(output / "target"),
        "RUSTFLAGS": f"-C link-arg=-T{script} -C no-vectorize-loops -C no-vectorize-slp",
    }
    subprocess.run(["cargo", "build", *(["--offline"] if offline else []), "--target", str(target),
                    "-Zunstable-options", "-Zbuild-std=core,alloc,compiler_builtins",
                    "-Zbuild-std-features=compiler-builtins-mem"],
                   cwd=bsp, env=environment, check=True)
    elf = output / "target" / target.stem / "debug/scarlet-abi-diff-kernel"
    image = output / "Image"
    # .ksym is allocatable but has no address, so it must not reach the Image.
    subprocess.run([shutil.which("llvm-objcopy") or "rust-objcopy", "--remove-section=.ksym",
                    "-O", "binary", str(elf), str(image)], check=True)
    return image
