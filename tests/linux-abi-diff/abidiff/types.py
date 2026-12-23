"""How values and structures are compared.

A result or a field is compared exactly unless it legitimately differs between
two kernels (addresses, process IDs, times). Those are reduced to a class."""

import struct

# Return values. Errors are always compared exactly; these apply to success.
RESULT_MODES = {
    "exact": lambda value: value,
    "pos": lambda value: "positive" if value > 0 else value,
    "addr": lambda value: "address" if value & 0xfff == 0 else "unaligned address",
    "any": lambda value: "success",
    "ignore": lambda value: "ignored",
}
RESULTS = {
    **dict.fromkeys(("getpid", "gettid", "getpgid", "getsid", "setsid", "clone", "clone3",
                     "set_tid_address", "wait4", "x_fork_exit", "x_fork_pause", "x_fork_kill",
                     "timer_getoverrun"), "pos"),
    **dict.fromkeys(("mmap", "mremap", "brk", "shmat"), "addr"),
    **dict.fromkeys(("getppid", "sched_getaffinity", "getdents64", "syslog"), "any"),
}

# name: (size, [(field, offset, struct format, mode)])
STRUCTURES = {
    "u32": (4, [("value", 0, "I", "exact")]),
    "i32": (4, [("value", 0, "i", "exact")]),
    "u64": (8, [("value", 0, "Q", "exact")]),
    "pid": (4, [("value", 0, "i", "pos")]),
    "ignored": (256, []),
    "fds": (8, [("0", 0, "i", "exact"), ("1", 4, "i", "exact")]),
    "stat": (128, [("mode", 16, "I", "exact"), ("nlink", 20, "I", "exact"),
                   ("uid", 24, "I", "exact"), ("gid", 28, "I", "exact"),
                   ("size", 48, "q", "exact"), ("blksize", 56, "i", "exact"),
                   ("blocks", 64, "q", "exact")]),
    # Directory sizes and link counts are the file system's own business.
    "dirstat": (128, [("mode", 16, "I", "exact"), ("uid", 24, "I", "exact"),
                      ("gid", 28, "I", "exact")]),
    "statx": (256, [("mask", 0, "I", "exact"), ("blksize", 4, "I", "exact"),
                    ("nlink", 16, "I", "exact"), ("uid", 20, "I", "exact"),
                    ("gid", 24, "I", "exact"), ("mode", 28, "H", "exact"),
                    ("size", 40, "Q", "exact"), ("blocks", 48, "Q", "exact")]),
    "statfs": (120, [("type", 0, "q", "exact"), ("bsize", 8, "q", "exact"),
                     ("namelen", 64, "q", "exact"), ("frsize", 72, "q", "exact")]),
    # The two timestamps utimensat sets.
    "stattimes": (128, [("atime", 72, "q", "exact"), ("atime_nsec", 80, "Q", "exact"),
                        ("mtime", 88, "q", "exact"), ("mtime_nsec", 96, "Q", "exact")]),
    "timespec": (16, [("sec", 0, "q", "pos"), ("nsec", 8, "q", "ignore")]),
    "itimerspec": (32, [("interval_sec", 0, "q", "exact"), ("interval_nsec", 8, "q", "exact"),
                        ("value_sec", 16, "q", "ignore"), ("value_nsec", 24, "q", "ignore")]),
    "rlimit": (16, [("cur", 0, "Q", "exact"), ("max", 8, "Q", "exact")]),
    "siginfo": (128, [("signo", 0, "i", "exact"), ("errno", 4, "i", "exact"),
                      ("code", 8, "i", "exact"), ("pid", 16, "i", "pos"),
                      ("uid", 20, "I", "exact"), ("status", 24, "i", "exact")]),
    "sigset": (8, [("set", 0, "Q", "exact")]),
    "sigaction": (32, [("handler", 0, "Q", "exact"), ("flags", 8, "Q", "exact")]),
    "sigaltstack": (24, [("sp", 0, "Q", "exact"), ("flags", 8, "i", "exact"),
                         ("size", 16, "Q", "exact")]),
    "pollfd": (8, [("fd", 0, "i", "exact"), ("events", 4, "H", "exact"),
                   ("revents", 6, "H", "exact")]),
    "epoll": (16, [("events", 0, "I", "exact"), ("data", 8, "Q", "exact")]),
    "flock": (32, [("type", 0, "h", "exact"), ("whence", 2, "h", "exact"),
                   ("start", 8, "q", "exact"), ("len", 16, "q", "exact"),
                   ("pid", 24, "i", "pos")]),
    "sigfd": (128, [("signo", 0, "I", "exact"), ("errno", 4, "i", "exact"),
                    ("code", 8, "i", "exact"), ("pid", 12, "I", "pos"),
                    ("uid", 16, "I", "exact"), ("status", 40, "i", "exact")]),
    "utsname": (390, [("sysname", 0, "65s", "exact"), ("machine", 260, "65s", "exact")]),
    "dirents": (1024, []),
}


def size(name):
    if name not in STRUCTURES:
        raise ValueError(f"unknown structure {name}")
    return STRUCTURES[name][0]


def result(mode, value):
    return value if value < 0 else RESULT_MODES[mode](value)


def directory_entries(data, length):
    entries, offset = [], 0
    while offset + 19 <= min(length, len(data)):
        record, kind = struct.unpack_from("<HB", data, offset + 16)
        if record < 19:
            return ["malformed record"]
        name = data[offset + 19:offset + record].split(b"\0")[0]
        entries.append(f"{name.decode(errors='replace')}:{kind}")
        offset += record
    # The order of a directory is not part of the ABI.
    return sorted(entries)


def decode(name, data, returned):
    """A comparable form of a reported buffer."""
    if name is None:
        return data.hex()
    if name == "dirents":
        return {"entries": directory_entries(data, returned)}
    decoded = {}
    for label, offset, code, mode in STRUCTURES[name][1]:
        if offset + struct.calcsize(code) > len(data):
            decoded[label] = "missing"
            continue
        value = struct.unpack_from("<" + code, data, offset)[0]
        if isinstance(value, bytes):
            decoded[label] = value.split(b"\0")[0].decode(errors="replace")
        else:
            decoded[label] = RESULT_MODES[mode](value)
    return decoded
