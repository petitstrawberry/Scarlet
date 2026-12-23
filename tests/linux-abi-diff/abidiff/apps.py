"""Real programs: where they come from, and their calls as programs of our own."""

import hashlib
import re

from . import dsl, kernels, types

BUSYBOX = {
    "aarch64": {
        "url": "https://snapshot.debian.org/archive/debian/20251001T000000Z/pool/main/b/"
               "busybox/busybox-static_1.37.0-6+b3_arm64.deb",
        "sha256": "6edb73f8e0aaa08e144c6bba8122e269d2f6be6d6c30323509e602ca50220771",
        "member": "./usr/bin/busybox",
    },
}


def busybox(arch, work):
    source = BUSYBOX[arch]
    binary = work / "apps" / f"busybox-{arch}-{source['sha256'][:12]}"
    if not binary.is_file():
        package = kernels.download(source["url"], source["sha256"],
                                   work / "downloads" / source["url"].rsplit("/", 1)[1])
        binary.parent.mkdir(parents=True, exist_ok=True)
        binary.write_bytes(kernels.deb_member(package, source["member"]))
        binary.chmod(0o755)
    return {"bin/busybox": str(binary)}


# How to repeat a recorded call. Argument kinds:
#   fd     a descriptor        path   a string           str  a string
#   int    the number itself   addr   a mapped address   0    always zero
#   in:N   N input bytes       in@K   input whose length is argument K
#   out:T  a structure         out@K  output whose length is argument K
SIGNATURES = {
    "openat": "fd path int int", "close": "fd", "read": "fd out@2 int", "write": "fd in@2 int",
    "pread64": "fd out@2 int int", "pwrite64": "fd in@2 int int", "lseek": "fd int int",
    "dup": "fd", "dup3": "fd fd int", "fcntl": "fd int int", "ftruncate": "fd int",
    "fstat": "fd out:stat", "newfstatat": "fd path out:stat int",
    "statx": "fd path int int out:statx", "statfs": "path out:statfs",
    "fstatfs": "fd out:statfs", "getdents64": "fd out:dirents int",
    "readlinkat": "fd path out@3 int", "faccessat": "fd path int",
    "faccessat2": "fd path int int", "mkdirat": "fd path int", "unlinkat": "fd path int",
    "symlinkat": "str fd path", "linkat": "fd path fd path int",
    "renameat": "fd path fd path", "renameat2": "fd path fd path int",
    "mknodat": "fd path int int", "fchmod": "fd int", "fchmodat": "fd path int",
    "fchown": "fd int int", "fchownat": "fd path int int int", "chdir": "path", "fchdir": "fd",
    "getcwd": "out@1 int", "umask": "int", "utimensat": "fd path in:32 int",
    "sendfile": "fd fd 0 int", "fsync": "fd", "flock": "fd int", "pipe2": "out:fds int",
    "mmap": "addr int int int fd int", "munmap": "addr int", "mprotect": "addr int int",
    "madvise": "addr int int", "getpid": "", "getppid": "", "gettid": "", "getuid": "",
    "geteuid": "", "getgid": "", "getegid": "", "setuid": "int", "setgid": "int",
    "setgroups": "int in:8", "setsid": "", "getpgid": "int", "setpgid": "int int",
    "getpriority": "int int", "setpriority": "int int int", "sched_yield": "",
    "sched_getaffinity": "int int out:ignored", "getgroups": "int out:ignored",
    "prlimit64": "int int in:16 out:rlimit", "uname": "out:utsname", "sysinfo": "out:ignored",
    "clock_gettime": "int out:ignored", "getrandom": "out:ignored int int",
    "rt_sigprocmask": "int in:8 out:sigset int", "chroot": "path",
    "mount": "str path str int 0", "umount2": "path int", "sync": "",
    "socket": "int int int", "eventfd2": "int int", "epoll_create1": "int",
}
NEW_DESCRIPTOR = {"openat", "dup", "dup3", "socket", "eventfd2", "epoll_create1"}
LIMIT = 512


def quote(data):
    return '"' + "".join(chr(byte) if 32 <= byte < 127 and chr(byte) not in '"\\?'
                         else f"\\{byte:03o}" for byte in data) + '"'


class Unrepeatable(Exception):
    pass


class Recording:
    """Turns recorded calls into steps, following descriptors and mappings."""

    def __init__(self, names):
        self.names = names
        self.descriptors = {}
        self.mappings = []
        self.steps = []
        self.skipped = {}

    def descriptor(self, value):
        value &= 0xffffffff
        if value >= 1 << 31:
            value -= 1 << 32
        if value == -100:
            return "AT_FDCWD"
        return self.descriptors.get(value, str(value))

    def address(self, value):
        if value == 0:
            return "0"
        for name, start, length in reversed(self.mappings):
            if start <= value < start + length:
                return f"${name}" + (f" + {value - start}" if value > start else "")
        raise Unrepeatable("an address it did not map")

    def argument(self, kind, index, call):
        value = call["args"][index]
        memory = call["memory"].get(str(index))
        data = bytes.fromhex(memory) if memory else None
        if kind == "0":
            return "0"
        if kind == "int":
            return str(value)
        if kind == "fd":
            return self.descriptor(value)
        if kind == "addr":
            return self.address(value)
        if value == 0:
            return "0"
        if kind in ("path", "str"):
            if data is None or b"\0" not in data:
                raise Unrepeatable("an unreadable string")
            return quote(re.sub(rb"^/tmp/w\d+", b".", data.split(b"\0")[0]))
        if kind.startswith("out:"):
            return kind
        if kind.startswith("out@"):
            return f"out[{max(1, min(LIMIT, call['args'][int(kind[4:])]))}]"
        length = int(kind[3:]) if kind[2] == ":" else min(LIMIT, call["args"][int(kind[3:])])
        if data is None or length > len(data):
            raise Unrepeatable("input that was not recorded whole")
        return f"in{{str {quote(data[:length])}}}" if length else '""'

    def add(self, call):
        name = self.names.get(call["number"], str(call["number"]))
        signature = SIGNATURES.get(name)
        try:
            if signature is None:
                raise Unrepeatable("no signature")
            kinds = signature.split()
            arguments = [self.argument(kind, index, call) for index, kind in enumerate(kinds)]
            for kind in kinds:
                if "@" in kind:
                    length = int(kind.split("@")[1])
                    arguments[length] = str(min(LIMIT, call["args"][length]))
            if name == "getdents64":
                arguments[2] = "1024"
            if name == "mmap" and call["args"][3] & 0x10 and arguments[0] == "0":
                raise Unrepeatable("a fixed mapping")
        except Unrepeatable as reason:
            self.skipped[f"{name}: {reason}"] = self.skipped.get(f"{name}: {reason}", 0) + 1
            return
        variable, result = None, call["ret"]
        if result is not None and result >= 0:
            if name in NEW_DESCRIPTOR or name == "fcntl" and call["args"][1] in (0, 1030):
                variable = f"f{len(self.steps)}"
                self.descriptors[result] = f"${variable}"
            elif name == "mmap":
                variable = f"m{len(self.steps)}"
                self.mappings.append((variable, result, call["args"][1]))
            elif name == "pipe2":
                buffer = f"p{len(self.steps)}"
                arguments[0] += f"@{buffer}"
                # The numbers a pipe got are the two lowest free ones.
                free = [number for number in range(3, 1000)
                        if number not in self.descriptors][:2]
                for number, end in zip(free, (0, 1)):
                    self.descriptors[number] = f"${buffer}.{end}"
        text = f"{name}({', '.join(arguments)})"
        self.steps.append(dsl.Step.parse(f"{variable} = {text}" if variable else text))
        if name == "close":
            self.descriptors.pop(call["args"][0], None)


def replay(command, result, names):
    """The recorded calls of one command as a program, or None."""
    recording = Recording(names)
    calls = result.get("trace", [])
    # Everything before the execve belongs to the runner.
    start = next((index + 1 for index, call in enumerate(calls)
                  if names.get(call["number"]) == "execve" and call["ret"] == 0), 0)
    for call in calls[start:]:
        recording.add(call)
    if not recording.steps:
        return None, recording.skipped
    name = command.name.replace("app-", "replay-", 1)
    return dsl.Program(name, recording.steps, suite="replay", origin=command.name,
                       files=command.files), recording.skipped
