"""The Linux Test Project's system call tests: pinned source, cross build, cases."""

import fcntl
import os
from pathlib import Path
import shutil
import subprocess
import tarfile

from . import guest, kernels, suites

VERSION = "20250930"
URL = ("https://github.com/linux-test-project/ltp/releases/download/"
       f"{VERSION}/ltp-full-{VERSION}.tar.xz")
SHA256 = "048fa4d69ddbe8a94aa15da9bdc85713ab07a0abbc3de2b8bdd9757644aef1e4"
LIST = suites.HERE / "ltp.txt"


def selection():
    directories, excluded = [], set()
    for line in LIST.read_text().splitlines():
        for word in line.split("#")[0].split():
            if word.startswith("-"):
                excluded.add(word[1:])
            else:
                directories.append(word)
    return directories, excluded


def build(arch, work, log):
    """Build the selected directories statically. Returns the source tree."""
    base = work / f"ltp-{arch}"
    base.mkdir(parents=True, exist_ok=True)
    source = base / f"ltp-full-{VERSION}"
    compiler = guest.compiler(arch)
    host = subprocess.run([compiler, "-dumpmachine"], capture_output=True, text=True,
                          check=True).stdout.strip()
    with (base / "lock").open("w") as lock, (base / "build.log").open("ab") as output:
        fcntl.flock(lock, fcntl.LOCK_EX)

        def run(*command, cwd=source):
            result = subprocess.run(command, cwd=cwd, stdout=output, stderr=subprocess.STDOUT)
            return result.returncode == 0
        if not (source / "include/config.h").is_file():
            log(f"preparing LTP {VERSION}")
            archive = kernels.download(URL, SHA256, work / "downloads" / URL.rsplit("/", 1)[1])
            shutil.rmtree(source, ignore_errors=True)
            with tarfile.open(archive) as files:
                files.extractall(base, filter="data")
            # A static glibc has an internal clone3 that its headers do not declare.
            if not run("./configure", f"--host={host}", f"CC={compiler}", "LDFLAGS=-static -s",
                       "--without-numa", "ac_cv_func_clone3=no"):
                raise RuntimeError(f"cannot configure LTP; see {base / 'build.log'}")
        directories, _ = selection()
        jobs = f"-j{os.cpu_count() or 1}"
        todo = [name for name in directories if not (base / f"built-{name}").is_file()]
        if todo:
            log(f"building {len(todo)} LTP directories")
            if not run("make", jobs, "-C", "lib"):
                raise RuntimeError(f"cannot build LTP's library; see {base / 'build.log'}")
            rules = "".join(f"\n{name}:\n\t-$(MAKE) -k -C testcases/kernel/syscalls/{name}\n"
                            for name in todo)
            makefile = base / "selected.mk"
            makefile.write_text(f".PHONY: all {' '.join(todo)}\nall: {' '.join(todo)}\n{rules}")
            run("make", jobs, "-f", str(makefile))
            for name in todo:
                (base / f"built-{name}").touch()
    return source


def commands(source):
    """The selected tests with the arguments LTP's own run list gives them."""
    directories, excluded = selection()
    binaries = {}
    for name in directories:
        for path in (source / "testcases/kernel/syscalls" / name).iterdir():
            if path.is_file() and not path.is_symlink() and os.access(path, os.X_OK) \
                    and path.read_bytes()[:4] == b"\x7fELF":
                binaries[path.name] = (path, name)
    result = []
    for line in (source / "runtest/syscalls").read_text().splitlines():
        words = line.split("#")[0].split()
        if len(words) < 2 or words[1] not in binaries or words[0] in excluded:
            continue
        path, directory = binaries[words[1]]
        # Helpers that a test executes are named after it.
        files = {f"ltp/{other}": str(found) for other, (found, owner) in binaries.items()
                 if owner == directory and other.startswith(words[1])}
        result.append(suites.Command(f"ltp-{words[0]}", [f"/ltp/{words[1]}", *words[2:]],
                                     suite="ltp", style="ltp", timeout_ms=30000,
                                     origin=f"LTP {VERSION} {directory}", call=directory,
                                     files=files))
    return result
