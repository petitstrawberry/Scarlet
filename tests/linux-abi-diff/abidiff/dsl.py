"""Small system call programs: parsing, dependencies and translation to C.

The syntax is described in README.md ("Writing programs")."""

from dataclasses import dataclass, field
import re

from . import kernels, types

ESCAPED = re.compile(r'"(?:[^"\\]|\\.)*"')
STEP = re.compile(r"^(?:(\w+)\s*=\s*)?(\w+)\((.*)\)\s*(?:~(\w+))?$", re.S)
BUFFER = re.compile(r"^(out|inout|in)?(?::(\w+))?(?:\[([^\]]+)\])?\s*(\{.*\})?\s*(?:@(\w+))?$", re.S)
VARIABLE = re.compile(r"\$(\w+)(?:\.(\d+))?")
# "@name" after a buffer names it; anywhere else it is that buffer's address.
DEFINITION = re.compile(r"(?<=[\w\]}])@(\w+)")
REFERENCE = re.compile(r"(?<![\w\]}])@(\w+)")
PSEUDO = {"x_fork_exit", "x_fork_pause", "x_fork_kill", "x_handler", "x_sigcount",
          "x_load", "x_store", "x_sleep_ms"}


class ProgramError(ValueError):
    pass


def split_arguments(text):
    """Split on commas outside strings, braces, brackets and parentheses."""
    parts, depth, start, index = [], 0, 0, 0
    while index < len(text):
        character = text[index]
        if character == '"':
            match = ESCAPED.match(text, index)
            if not match:
                raise ProgramError(f"unterminated string: {text}")
            index = match.end()
            continue
        if character in "({[":
            depth += 1
        elif character in ")}]":
            depth -= 1
        elif character == "," and depth == 0:
            parts.append(text[start:index].strip())
            start = index + 1
        index += 1
    last = text[start:].strip()
    if last or parts:
        parts.append(last)
    return parts


def outside_strings(text):
    return ESCAPED.sub('""', text)


@dataclass
class Step:
    text: str
    call: str
    arguments: list
    variable: str | None
    result: str | None  # how to compare the return value

    @classmethod
    def parse(cls, text):
        match = STEP.match(text.strip())
        if not match:
            raise ProgramError(f"not a call: {text!r}")
        variable, call, arguments, result = match.groups()
        if result and result not in types.RESULT_MODES:
            raise ProgramError(f"unknown result mode ~{result}")
        return cls(text.strip(), call, split_arguments(arguments), variable, result)

    @property
    def defines(self):
        names = set(DEFINITION.findall(outside_strings(" , ".join(self.arguments))))
        return names | ({self.variable} if self.variable else set())

    @property
    def uses(self):
        plain = outside_strings(" , ".join(self.arguments))
        names = {match.group(1) for match in VARIABLE.finditer(plain)}
        return names | set(REFERENCE.findall(plain))

    def result_mode(self):
        return self.result or types.RESULTS.get(self.call, "exact")

    def output_types(self):
        """The type of each reported buffer, in order; None is raw bytes."""
        outputs = []
        translator = Translator(Program("", [self]))
        for argument in self.arguments:
            translator.argument(argument, outputs)
        return [kind for _, _, kind in outputs]


@dataclass
class Program:
    name: str
    steps: list
    suite: str = "prog"
    timeout_ms: int = 3000
    origin: str = ""
    files: dict = field(default_factory=dict)  # path in the guest: path on the host

    def text(self):
        lines = [f"[{self.name}]"]
        if self.timeout_ms != 3000:
            lines.append(f"timeout: {self.timeout_ms}")
        return "\n".join(lines + [step.text for step in self.steps]) + "\n"

    def cache_key(self):
        contents = {name: kernels.digest(path) for name, path in self.files.items()}
        return ["program", self.timeout_ms, contents, Translator(self).translate("program")]

    def keep(self, indexes, name=None):
        return Program(name or self.name, [self.steps[index] for index in sorted(indexes)],
                       self.suite, self.timeout_ms, self.origin, self.files)

    def check(self):
        known = set()
        for step in self.steps:
            missing = step.uses - known
            if missing:
                raise ProgramError(f"{self.name}: {step.text}: undefined {sorted(missing)}")
            known |= step.defines

    def needed(self, wanted):
        """`wanted` and the steps that define what those use."""
        wanted = set(wanted)
        for index in reversed(range(len(self.steps))):
            if index in wanted:
                for name in self.steps[index].uses:
                    wanted.add(max(earlier for earlier in range(index)
                                   if name in self.steps[earlier].defines))
        return wanted

    def with_dependents(self, dropped):
        """`dropped` and every step that then lacks a variable."""
        dropped = set(dropped)
        known = set()
        for index, step in enumerate(self.steps):
            if index in dropped or step.uses - known:
                dropped.add(index)
            else:
                known |= step.defines
        return dropped


def parse_programs(text, origin=""):
    programs, current = [], None
    for number, line in enumerate(text.splitlines(), 1):
        line = line.strip()
        if not line or line.startswith("#"):
            continue
        header = re.fullmatch(r"\[([\w.+-]+)\]", line)
        if header:
            current = Program(header.group(1), [], origin=origin)
            programs.append(current)
            continue
        if current is None:
            raise ProgramError(f"{origin}:{number}: a call before any [name]")
        if match := re.fullmatch(r"timeout:\s*(\d+)", line):
            current.timeout_ms = int(match.group(1))
            continue
        try:
            current.steps.append(Step.parse(line))
        except ProgramError as error:
            raise ProgramError(f"{origin}:{number}: {error}") from None
    for program in programs:
        program.check()
    return programs


class Translator:
    """One program as a C function."""

    def __init__(self, program):
        self.program = program
        self.lines = []
        self.buffers = 0

    def expression(self, text):
        def variable(match):
            name, index = match.groups()
            if index is None:
                return f"v_{name}"
            return f"((long)(int)get(b_{name} + {4 * int(index)}, 4))"
        text = VARIABLE.sub(variable, text)
        return REFERENCE.sub(r"((long)b_\1)", text)

    def buffer(self, name, size, fill):
        self.buffers += 1
        name = f"b_{name}" if name else f"t{self.buffers}"
        self.lines.append(f"    static u8 {name}[({size}) + 8] __attribute__((aligned(16)));")
        self.lines.append(f"    memset({name}, {fill}, {size});")
        return name

    def element(self, buffer, offset, text, outputs):
        match = re.match(r"^(u8|u16|u32|u64|ptr|pad|str)\s+(.*)$", text, re.S)
        if not match:
            raise ProgramError(f"{self.program.name}: bad field {text!r}")
        kind, value = match.groups()
        if kind == "pad":
            return offset + int(value)
        if kind == "str":
            size = f"(sizeof({value}) - 1)"
            self.lines.append(f"    memcpy({buffer} + {offset}, {value}, {size});")
            return offset + len(eval_c_string(value))
        if kind == "ptr":
            value, size = self.argument(value, outputs), 8
        else:
            value, size = self.expression(value), int(kind[1:]) // 8
        self.lines.append(f"    put({buffer} + {offset}, (u64)({value}), {size});")
        return offset + size

    def argument(self, text, outputs):
        if ESCAPED.fullmatch(text):
            return f"(long){text}"
        match = BUFFER.match(text)
        if match and not text.startswith("@") and (match.group(1) or match.group(4)):
            direction, kind, count, fields, name = match.groups()
            if fields is None and direction == "in":
                raise ProgramError(f"{self.program.name}: {text!r} has no contents")
            elements = split_arguments(fields[1:-1]) if fields else []
            size = types.size(kind) if kind else count
            if size is None:
                size = field_size(elements)
            buffer = self.buffer(name, size, "0xaa" if direction == "out" else 0)
            offset = 0
            for element in elements:
                offset = self.element(buffer, offset, element, outputs)
            if direction in ("out", "inout"):
                outputs.append((buffer, size, kind))
            return f"(long){buffer}"
        return f"(long)({self.expression(text)})"

    def translate(self, function):
        self.lines = [f"static void {function}(void)", "{"]
        for index, step in enumerate(self.program.steps):
            outputs = []
            values = [self.argument(argument, outputs) for argument in step.arguments]
            if step.call in PSEUDO:
                call = f"note({index}, {step.call}({', '.join(values)}))"
            else:
                values += ["0"] * (6 - len(values))
                number = re.fullmatch(r"syscall_(\d+)", step.call)
                number = number.group(1) if number else f"__NR_{step.call}"
                call = f"step({index}, {number}, {', '.join(values)})"
            if step.variable:
                self.lines.append(f"    long v_{step.variable} = {call};")
                self.lines.append(f"    (void)v_{step.variable};")
            else:
                self.lines.append(f"    {call};")
            for number, (buffer, size, _) in enumerate(outputs):
                self.lines.append(f"    dump({index}, {number}, {buffer}, {size});")
        self.lines.append("}")
        return "\n".join(self.lines)


def eval_c_string(text):
    return text[1:-1].encode().decode("unicode_escape")


def field_size(elements):
    total = 0
    for element in elements:
        kind, _, value = element.partition(" ")
        total += {"ptr": 8, "u8": 1, "u16": 2, "u32": 4, "u64": 8}.get(kind, 0)
        if kind == "pad":
            total += int(value)
        elif kind == "str":
            total += len(eval_c_string(value.strip()))
    return total


def c_string(text):
    return '"' + "".join(c if c.isprintable() and c not in '"\\?' else f"\\{ord(c):03o}"
                         for c in text) + '"'


def generate(programs, commands=()):
    """The C tables and functions of one guest image."""
    source = ['#include "runner.h"', ""]
    for index, program in enumerate(programs):
        source += [f"/* {program.name} */", Translator(program).translate(f"program_{index}"), ""]
    source.append("const struct program programs[] = {")
    source += [f"    {{ {c_string(program.name)}, program_{index}, {program.timeout_ms} }},"
               for index, program in enumerate(programs)]
    source += ["    { 0, 0, 0 }", "};", f"const int program_count = {len(programs)};", ""]
    for index, command in enumerate(commands):
        words = ", ".join(map(c_string, command.argv))
        source.append(f"static const char *const argv_{index}[] = {{ {words}, 0 }};")
    source.append("const struct command commands[] = {")
    source += [f"    {{ {c_string(command.name)}, argv_{index}, {command.timeout_ms}, "
               f"{int(command.trace)} }}," for index, command in enumerate(commands)]
    source += ["    { 0, 0, 0, 0 }", "};", f"const int command_count = {len(commands)};", ""]
    return "\n".join(source)
