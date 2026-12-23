"""Build the guest image, boot it on either kernel and collect its records."""

from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
import hashlib
import importlib.util
import json
import os
from pathlib import Path
import re
import selectors
import shutil
import subprocess
import tempfile
import time

from . import dsl, kernels

HERE = Path(__file__).resolve().parent.parent
RECORD = re.compile(rb"@A (.*?) \* (\d+)\r?$")
# Bump when the meaning of a cached result changes.
CACHE_VERSION = 1

# The archive writer and the panic pattern of the loader smoke test.
_spec = importlib.util.spec_from_file_location(
    "loader_smoke_qemu", kernels.REPO / "tests/loader-smoke/run-qemu.py")
smoke = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(smoke)

# What programs that look up users expect.
FILES = {
    "etc/passwd": "root:x:0:0:root:/tmp:/bin/sh\ndaemon:x:1:1::/:/bin/false\n"
                  "bin:x:2:2::/:/bin/false\nnobody:x:65534:65534::/:/bin/false\n",
    "etc/group": "root:x:0:\ndaemon:x:1:\nbin:x:2:\nusers:x:100:\nnogroup:x:65534:\n",
}
ARCHES = {
    "aarch64": {
        "compilers": ["aarch64-linux-gnu-gcc", "aarch64-unknown-linux-gnu-gcc",
                      "aarch64-linux-musl-gcc"],
        "qemu": ["qemu-system-aarch64", "-machine", "virt,gic-version=3,acpi=off", "-cpu", "max"],
        "console": "ttyAMA0",
    },
}


@dataclass(frozen=True)
class Target:
    name: str  # "linux" or "scarlet"
    arch: str
    image: Path
    digest: str
    cache: Path | None = None


def compiler(arch):
    if override := os.environ.get("ABIDIFF_CC"):
        return override
    for name in ARCHES[arch]["compilers"]:
        if shutil.which(name):
            return name
    raise RuntimeError("no cross compiler; install one of "
                       + ", ".join(ARCHES[arch]["compilers"]) + " or set ABIDIFF_CC")


def compile_static(arch, sources, output):
    result = subprocess.run(
        [compiler(arch), "-static", "-nostdlib", "-ffreestanding", "-fno-stack-protector",
         "-fno-pic", "-no-pie", "-O1", "-g0", "-Wall", "-Wno-int-conversion",
         "-Wno-unused-function", "-Wno-overflow", "-Wl,--build-id=none", "-I", str(HERE / "guest"),
         *map(str, sources), "-o", str(output)],
        capture_output=True, text=True)
    if result.returncode:
        raise RuntimeError(f"cannot compile the guest programs:\n{result.stderr[-6000:]}")


def build_guest(target, programs, commands, staging, scratch):
    """/init: the runner, or on Scarlet a native program that starts it."""
    source = scratch / "programs.c"
    source.write_text(dsl.generate(programs, commands))
    scarlet = target.name == "scarlet"
    compile_static(target.arch, [HERE / "guest/runner.c", source],
                   staging / ("runner" if scarlet else "init"))
    if scarlet:
        init = staging / "init"
        compile_static(target.arch, [HERE / "guest/scarlet-init.c"], init)
        image = bytearray(init.read_bytes())
        image[7] = 83  # ELFOSABI_SCARLET
        init.write_bytes(image)


def empty_result():
    return {"state": "missing", "status": None, "steps": {}, "data": {}, "output": "", "log": []}


class Collector:
    """Turns the console stream into per-case results."""

    def __init__(self):
        self.results = {}
        self.current = None
        self.output = {}
        self.dirty = set()
        self.done = False
        self.started = False

    def line(self, line):
        match = RECORD.search(line)
        if not match:
            if self.current is not None:
                text = line.decode(errors="replace").strip()
                if b"@A " in line:
                    self.dirty.add(self.current)
                elif text and len(self.results[self.current]["log"]) < 4000:
                    self.results[self.current]["log"].append(text)
            return
        body, checksum = match.groups()
        total = 0
        for byte in body:
            total = (total * 31 + byte) & 0xffffff
        if total != int(checksum):
            if self.current is not None:
                self.dirty.add(self.current)
            return
        kind, *fields = body.decode().split()
        if kind == "H":
            self.started = True
        elif kind == "Z":
            self.done = True
        elif kind == "B":
            self.current = int(fields[0])
            self.results[self.current] = empty_result() | {"state": "running"}
            self.output[self.current] = bytearray()
        elif int(fields[0]) != self.current:
            # A process of an earlier case that outlived it.
            return
        elif kind == "R":
            self.results[self.current]["steps"][fields[1]] = int(fields[2])
        elif kind == "D":
            buffers = self.results[self.current]["data"]
            key = f"{fields[1]}.{fields[2]}"
            buffers[key] = buffers.get(key, "") + fields[4].replace("-", "")
        elif kind == "S":
            self.output[self.current] += bytes.fromhex(fields[4].replace("-", ""))
        elif kind == "T":
            self.results[self.current].setdefault("trace", []).append(
                {"number": int(fields[2]), "args": [int(value) for value in fields[3:9]],
                 "memory": {}, "ret": None})
        elif kind == "M":
            call = self.results[self.current]["trace"][int(fields[1])]
            call["memory"][fields[2]] = fields[4]
        elif kind == "U":
            self.results[self.current]["trace"][int(fields[1])]["ret"] = int(fields[2])
        elif kind == "E":
            result = self.results[self.current]
            result["status"] = int(fields[1])
            result["state"] = {-1: "timeout", -2: "unreaped", -3: "not started"}.get(
                result["status"], "done")
            result["output"] = self.output[self.current].decode(errors="replace")
            self.current = None


def qemu_command(target, archive):
    settings = ARCHES[target.arch]
    append = f"console={settings['console']} init=/init"
    if target.name == "linux":
        append += " quiet panic=-1 mitigations=off"
    return [*settings["qemu"], "-accel", "tcg,thread=single", "-smp", "1", "-m", "2G",
            "-no-reboot", "-display", "none", "-monitor", "none", "-serial", "stdio",
            "-nic", "none", "-global", "virtio-mmio.force-legacy=false",
            "-kernel", str(target.image), "-initrd", str(archive), "-append", append]


def boot(target, archive, collector, serial, timeouts):
    """Run one guest to its end, a panic, or silence. Returns why it stopped.

    The runner ends a case after its timeout, so a guest that says nothing for
    longer than that has stopped working."""
    with subprocess.Popen(qemu_command(target, archive), stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT) as process:
        try:
            pending = b""
            panicked = None
            last = time.monotonic()
            with selectors.DefaultSelector() as selector:
                selector.register(process.stdout, selectors.EVENT_READ)
                while True:
                    now = time.monotonic()
                    if panicked and now > panicked + 0.5:
                        return "panic"
                    # A busy host can take long to bring a kernel up; between
                    # and in cases the guest is never silent for as long.
                    if not collector.started:
                        limit = 90
                    elif collector.current is None:
                        limit = 20
                    else:
                        limit = timeouts[collector.current] / 1000 + 5
                    if now > last + limit:
                        return "hang"
                    if not selector.select(0.25):
                        continue
                    data = os.read(process.stdout.fileno(), 65536)
                    if not data:
                        return "panic" if panicked else "exit"
                    last = now
                    serial.write(data)
                    *lines, pending = (pending + data).split(b"\n")
                    for line in lines:
                        if b"@A " not in line and smoke.PANIC.search(line):
                            panicked = panicked or now
                        collector.line(line)
                    if collector.done:
                        return "done"
        finally:
            if process.poll() is None:
                process.kill()
            process.wait()


def run_shard(target, programs, commands, artifacts):
    """Run cases in order, starting again after one that takes the kernel down."""
    count = len(programs) + len(commands)
    results = {}
    with tempfile.TemporaryDirectory(dir=artifacts) as scratch:
        scratch = Path(scratch)
        staging = scratch / "staging"
        staging.mkdir()
        for name in ("tmp", "proc", "sys", "dev", "etc", "var/tmp"):
            (staging / name).mkdir(parents=True, exist_ok=True)
        for name, text in FILES.items():
            (staging / name).write_text(text)
        for case in [*programs, *commands]:
            for name, source in case.files.items():
                destination = staging / name
                if not destination.exists():
                    destination.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copy2(source, destination)
        build_guest(target, programs, commands, staging, scratch)
        timeouts = [case.timeout_ms for case in [*programs, *commands]]
        start, failed_starts = 0, 0
        serial_path = artifacts / f"serial-{target.name}-{scratch.name}.log"
        with serial_path.open("wb") as serial:
            while start < count:
                (staging / "start").write_text(f"{start}\n")
                smoke.create_initramfs(staging, scratch / "initramfs.cpio")
                collector = Collector()
                reason = boot(target, scratch / "initramfs.cpio", collector, serial, timeouts)
                for index in collector.dirty:
                    collector.results[index]["state"] = "garbled"
                results.update(collector.results)
                if reason == "done":
                    break
                if collector.current is not None:
                    results[collector.current]["state"] = f"kernel {reason}"
                    results[collector.current]["output"] = collector.output[
                        collector.current].decode(errors="replace")
                    start = collector.current + 1
                elif collector.results:
                    start = max(collector.results) + 1
                else:
                    failed_starts += 1
                    if failed_starts > 1:
                        raise RuntimeError(f"{target.name} did not reach the guest runner "
                                           f"({reason}); see {serial_path}")
    return [results.get(index, empty_result()) for index in range(count)]


def runner_digest():
    total = hashlib.sha256(str(CACHE_VERSION).encode())
    for path in sorted((HERE / "guest").iterdir()):
        total.update(path.read_bytes())
    return total.hexdigest()


def cache_path(target, case):
    if not target.cache:
        return None
    key = json.dumps([target.digest, runner_digest(), case.cache_key()])
    return target.cache / f"{hashlib.sha256(key.encode()).hexdigest()}.json"


def run(target, programs, commands=(), artifacts=None, jobs=2):
    """Results of every case, in the order given: programs, then commands."""
    cases = [*programs, *commands]
    results = [None] * len(cases)
    paths = [cache_path(target, case) for case in cases]
    for index, path in enumerate(paths):
        if path and path.is_file():
            results[index] = json.loads(path.read_text())
    for attempt in range(3):
        todo = [index for index, result in enumerate(results)
                if result is None or result["state"] == "garbled"]
        if not todo:
            break
        # Static test binaries are large, so a guest gets a limited number of them.
        files = len({name for index in todo for name in cases[index].files})
        count = 1 if len(todo) < 24 else max(jobs, -(-files // 60))
        shards = [shard for shard in (todo[start::count] for start in range(count)) if shard]

        def work(shard):
            split = [index for index in shard if index < len(programs)]
            rest = [index for index in shard if index >= len(programs)]
            return split + rest, run_shard(target, [cases[index] for index in split],
                                           [cases[index] for index in rest], artifacts)
        with ThreadPoolExecutor(jobs) as pool:
            for indexes, shard_results in pool.map(work, shards):
                for index, result in zip(indexes, shard_results):
                    results[index] = result
                    if paths[index] and result["state"] not in ("garbled", "missing"):
                        paths[index].parent.mkdir(parents=True, exist_ok=True)
                        paths[index].write_text(json.dumps(result))
    return results


def run_both(linux, scarlet, programs, commands=(), **options):
    with ThreadPoolExecutor(2) as pool:
        first = pool.submit(run, linux, programs, commands, **options)
        second = pool.submit(run, scarlet, programs, commands, **options)
        return first.result(), second.result()
