"""The cases of each suite."""

from dataclasses import dataclass, field
from pathlib import Path
import re
import shlex

from . import dsl, kernels

HERE = Path(__file__).resolve().parent.parent
KERNEL_TABLE = HERE.parents[1] / "kernel/src/abi/linux/generic/mod.rs"

# Numbers that end, replace or duplicate the caller whatever their arguments.
SWEEP_SKIP = {93, 94, 139}
SWEEP_SKIP_ZERO = {
    220,  # clone(0) returns twice
    58,   # vhangup
    73, 72, 22, 441,  # wait for ever
    57,   # close(0) is covered and only shifts descriptors
}
SWEEP_NUMBERS = [*range(1, 244), *range(260, 295), *range(424, 451)]


@dataclass
class Command:
    name: str
    argv: list
    suite: str = "command"
    style: str = "output"  # output, sorted or ltp
    timeout_ms: int = 20000
    origin: str = ""
    trace: bool = False
    call: str = ""
    files: dict = field(default_factory=dict)  # path in the guest: path on the host

    def cache_key(self):
        contents = {name: kernels.digest(path) for name, path in self.files.items()}
        return ["command", self.timeout_ms, self.argv, self.trace, contents]


def programs(directory=HERE / "progs"):
    result = []
    for path in sorted(directory.glob("*.prog")):
        result += dsl.parse_programs(path.read_text(), path.name)
    names = [program.name for program in result]
    if len(names) != len(set(names)):
        raise dsl.ProgramError("duplicate program names")
    return result


def sweep(names):
    """Every system call number with arguments no call can use, to find missing ones."""
    result = []
    for number in SWEEP_NUMBERS:
        for label, value in (("bad", "-1"), ("zero", "0")):
            if number in SWEEP_SKIP or (label == "zero" and number in SWEEP_SKIP_ZERO):
                continue
            step = dsl.Step.parse(f"{names.get(number, f'syscall_{number}')}({', '.join([value] * 6)}) ~any")
            result.append(dsl.Program(f"sweep-{names.get(number, number)}-{label}", [step], suite="sweep",
                                      timeout_ms=1500, origin="sweep"))
    return result


def syscall_names():
    """Numbers and names from Scarlet's own table, for calls it knows."""
    table = KERNEL_TABLE.read_text().split("syscall_table! {", 1)[1].split(";\n    direct", 1)[0]
    return {int(number): (name, handler) for name, number, handler in
            re.findall(r"^\s*(\w+) = (\d+) => ([\w:]+)", table, re.M)}


def apps(files):
    """The command lines of apps.txt: "name [sorted]: command"."""
    result = []
    for number, line in enumerate((HERE / "apps.txt").read_text().splitlines(), 1):
        if not line.strip() or line.startswith("#"):
            continue
        match = re.fullmatch(r"([\w-]+)( sorted)?: (.+)", line)
        if not match:
            raise ValueError(f"apps.txt:{number}: expected 'name: command'")
        name, is_sorted, command = match.groups()
        result.append(Command(f"app-{name}", shlex.split(command), suite="apps", call=name,
                              style="sorted" if is_sorted else "output", origin="apps.txt",
                              files=files))
    return result


def matching(cases, patterns):
    if not patterns:
        return cases
    expressions = [re.compile(pattern) for pattern in patterns]
    return [case for case in cases if any(item.search(case.name) for item in expressions)]

