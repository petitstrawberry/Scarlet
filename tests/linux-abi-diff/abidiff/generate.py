"""Programs derived from a model of the system calls instead of written by hand.

A model (models/*.model) declares two kinds of space, and the programs cover each
completely up to a stated bound:

- `call`: the values each argument can take, split into valid and invalid (`!`)
  ones. Every combination of `strength` values of different arguments is used by
  some program whose other arguments are all valid, so that an unrelated error
  cannot hide it. `missing_tuples` checks that from the finished rows.
- `machine`: operations on some objects. Every sequence of `depth` operations
  whose variables exist is run, with observations after each operation.

Generation has no randomness: a model always gives the same programs. README.md
describes the syntax ("Models")."""

from dataclasses import dataclass, field
import itertools
import re

from .dsl import Program, ProgramError, Step

LIMIT = 4000  # programs of one call or machine
PLACEHOLDER = re.compile(r"<([^<>]+)>")
CALL = re.compile(r"call(?:\s+strength=(\d+))?\s+(?:\[([\w.-]+)\]\s+)?(.+)")
MACHINE = re.compile(r"machine\s+([\w.-]+)\s+depth=(\d+)")


@dataclass(frozen=True)
class Value:
    text: str
    setup: tuple = ()
    valid: bool = True


@dataclass
class Call:
    name: str
    template: str
    domains: list  # of lists of Value, one per placeholder
    strength: int
    before: list = field(default_factory=list)
    after: list = field(default_factory=list)
    origin: str = ""


@dataclass
class Machine:
    name: str
    depth: int
    setup: list = field(default_factory=list)
    operations: list = field(default_factory=list)
    observe: list = field(default_factory=list)
    origin: str = ""


# ---- covering arrays ----

def covered(row, domains, strength):
    """The tuples `row` tests: those whose other arguments are all valid."""
    invalid = {index for index, value in enumerate(row) if not domains[index][value].valid}
    if len(invalid) > strength:
        return set()
    return {tuple((index, row[index]) for index in indexes)
            for indexes in itertools.combinations(range(len(row)), strength)
            if invalid <= set(indexes)}


def tuples(domains, strength):
    """Every combination of `strength` values of different arguments, in order."""
    return [tuple(zip(indexes, values))
            for indexes in itertools.combinations(range(len(domains)), strength)
            for values in itertools.product(*(range(len(domains[index])) for index in indexes))]


def missing_tuples(rows, domains, strength):
    strength = min(strength, len(domains))
    found = set().union(*(covered(row, domains, strength) for row in rows)) if rows else set()
    return [item for item in tuples(domains, strength) if item not in found]


def covering_rows(domains, strength):
    """Greedy: complete each tuple still missing so that it covers most others."""
    strength = min(strength, len(domains))
    valid = [[index for index, value in enumerate(domain) if value.valid] for domain in domains]
    if not all(valid):
        raise ProgramError("every argument needs a valid value")
    remaining = dict.fromkeys(tuples(domains, strength))
    rows = []
    while remaining:
        row = dict(next(iter(remaining)))
        for index in range(len(domains)):
            if index in row:
                continue

            def gain(value):
                partial = row | {index: value}
                return sum(all(partial.get(at) == chosen for at, chosen in item)
                           for item in remaining if (index, value) in item)
            row[index] = max(valid[index], key=gain)
        row = tuple(row[index] for index in range(len(domains)))
        rows.append(row)
        for item in covered(row, domains, strength):
            remaining.pop(item, None)
        if len(rows) > LIMIT:
            raise ProgramError(f"more than {LIMIT} rows")
    return rows


def call_programs(call):
    if call.domains:
        rows = covering_rows(call.domains, call.strength)
        if missing_tuples(rows, call.domains, call.strength):
            raise ProgramError(f"{call.name}: the covering array is incomplete")
    else:
        rows = [()]
    programs = []
    for number, row in enumerate(rows):
        values = [domain[index] for domain, index in zip(call.domains, row)]
        texts = list(call.before)
        for value in values:
            texts += [text for text in value.setup if text not in texts]
        chosen = iter(values)
        texts.append(PLACEHOLDER.sub(lambda _: next(chosen).text, call.template))
        programs.append(build(f"gen-{call.name}-{number}", texts, call.after, call.origin))
    return programs


def build(name, texts, observations, origin):
    """`texts` as a program, then the observations whose variables exist."""
    program = Program(name, [Step.parse(text) for text in texts], suite="gen", origin=origin)
    known = {defined for step in program.steps for defined in step.defines}
    program.steps += [step for step in map(Step.parse, observations) if step.uses <= known]
    program.check()
    return program


# ---- state machines ----

def sequences(machine):
    """Every longest sequence of at most `depth` operations; prefixes are implied."""
    operations = [Step.parse(text) for text in machine.operations]
    known = {name for text in machine.setup for name in Step.parse(text).defines}

    def extend(prefix, defined):
        enabled = [index for index, step in enumerate(operations)
                   if step.uses <= defined and not step.defines & defined]
        if len(prefix) == machine.depth or not enabled:
            yield prefix
            return
        for index in enabled:
            yield from extend(prefix + (index,), defined | operations[index].defines)
    return list(itertools.islice(extend((), known), LIMIT + 1))


def machine_programs(machine):
    found = sequences(machine)
    if len(found) > LIMIT:
        raise ProgramError(f"{machine.name}: more than {LIMIT} sequences")
    programs = []
    observations = [Step.parse(text) for text in machine.observe]
    for sequence in found:
        steps = [Step.parse(text) for text in machine.setup]
        for index in sequence:
            steps.append(Step.parse(machine.operations[index]))
            known = {name for step in steps for name in step.defines}
            steps += [step for step in observations if step.uses <= known]
        name = f"gen-{machine.name}-" + ".".join(map(str, sequence))
        program = Program(name, steps, suite="gen", origin=machine.origin)
        program.check()
        programs.append(program)
    return programs


# ---- the model language ----

def split_top(text, separator):
    """Split on a separator surrounded by spaces, outside strings."""
    hidden = re.sub(r'"(?:[^"\\]|\\.)*"', lambda match: "_" * len(match.group()), text)
    parts, start = [], 0
    for match in re.finditer(rf"\s{re.escape(separator)}\s", hidden):
        parts.append(text[start:match.start()].strip())
        start = match.end()
    return parts + [text[start:].strip()]


def parse_value(text):
    valid = not text.startswith("!")
    value, *setup = split_top(text.removeprefix("!"), "with")
    steps = tuple(split_top(setup[0], ";")) if setup else ()
    if not value or len(setup) > 1:
        raise ProgramError(f"bad value {text!r}")
    return Value(value, steps, valid)


def parse(text, origin):
    calls, machines, domains = [], [], {}
    current = None
    for number, raw in enumerate(text.splitlines(), 1):
        line = raw.strip()
        if not line or line.startswith("#"):
            continue
        try:
            if raw[0].isspace():
                current = parse_member(line, current)
            elif match := re.fullmatch(r"domain\s+(\w+)", line):
                current = domains[match.group(1)] = []
            elif match := CALL.fullmatch(line):
                strength, name, template = match.groups()
                current = Call(name or template.split("(")[0].split()[-1], template,
                               [parse_domain(item, domains) for item in
                                PLACEHOLDER.findall(template)],
                               int(strength or 2), origin=origin)
                calls.append(current)
            elif match := MACHINE.fullmatch(line):
                current = Machine(match.group(1), int(match.group(2)), origin=origin)
                machines.append(current)
            else:
                raise ProgramError(f"expected domain, call or machine: {line!r}")
        except ProgramError as error:
            raise ProgramError(f"{origin}:{number}: {error}") from None
    return calls, machines


def parse_domain(text, domains):
    if re.fullmatch(r"[a-z]\w*", text):
        if text not in domains:
            raise ProgramError(f"unknown domain {text}")
        return domains[text]
    return [parse_value(item) for item in split_top(text, "|")]


def parse_member(line, current):
    if isinstance(current, list):
        current += [parse_value(item) for item in split_top(line, "|")]
        return current
    keyword, _, rest = line.partition(" ")
    names = {"before": "before", "after": "after"} if isinstance(current, Call) else \
        {"setup": "setup", "op": "operations", "observe": "observe"}
    if current is None or keyword not in names:
        raise ProgramError(f"unexpected {keyword!r}")
    Step.parse(rest)
    getattr(current, names[keyword]).append(rest.strip())
    return current


def programs(directory):
    """All programs of the models, and what they cover."""
    result, coverage = [], []
    for path in sorted(directory.glob("*.model")):
        calls, machines = parse(path.read_text(), path.name)
        for call in calls:
            made = call_programs(call)
            strength = min(call.strength, len(call.domains))
            coverage.append({"model": call.name, "origin": path.name, "strength": strength,
                             "values": [len(domain) for domain in call.domains],
                             "tuples": len(tuples(call.domains, strength)) if strength else 0,
                             "programs": len(made)})
            result += made
        for machine in machines:
            made = machine_programs(machine)
            coverage.append({"model": machine.name, "origin": path.name, "depth": machine.depth,
                             "operations": len(machine.operations), "programs": len(made)})
            result += made
    names = [program.name for program in result]
    if len(names) != len(set(names)):
        raise ProgramError("two models have the same name")
    return result, coverage
