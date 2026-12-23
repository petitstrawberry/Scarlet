"""Differences between the results of one case on the two kernels."""

import errno
import hashlib
import json
import re

from . import types

ENOSYS = -errno.ENOSYS


def error_name(value):
    if isinstance(value, int) and -4096 < value < 0:
        return errno.errorcode.get(-value, str(value))
    return value


def step_view(step, result, index):
    """What a step returned and wrote, without what may differ."""
    raw = result["steps"].get(str(index))
    if raw is None:
        return None
    data = {}
    if raw >= 0:
        for number, kind in enumerate(step.output_types()):
            text = result["data"].get(f"{index}.{number}")
            if text is not None and kind != "ignored":
                data[str(number)] = types.decode(kind, bytes.fromhex(text), raw)
    return {"ret": error_name(types.result(step.result_mode(), raw)), "raw": raw, "data": data}


def classify(linux, scarlet):
    if scarlet is None or linux is None:
        return "stopped"
    if scarlet["raw"] == ENOSYS != linux["raw"]:
        return "unimplemented"
    if linux["ret"] != scarlet["ret"]:
        if linux["raw"] < 0 and scarlet["raw"] < 0:
            return "errno"
        if linux["raw"] < 0:
            return "unexpected-success"
        return "unexpected-error" if scarlet["raw"] < 0 else "return-value"
    if linux["data"] != scarlet["data"]:
        return "data"
    return None


def visible(view):
    return view and {key: view[key] for key in ("ret", "data") if view[key] != {}}


def signature(call, kind, linux, scarlet):
    """Equal for two sightings of the same divergence."""
    if kind == "unimplemented":
        # However many ways a missing call is called, it is one gap.
        linux, scarlet = None, None
    text = json.dumps([call, kind, visible(linux), visible(scarlet)], sort_keys=True)
    return hashlib.sha256(text.encode()).hexdigest()[:12]


def program_differences(program, linux, scarlet):
    """Every differing step; only the first is certainly not a consequence."""
    differences = []
    stopped = False
    for index, step in enumerate(program.steps):
        first, second = (step_view(step, result, index) for result in (linux, scarlet))
        if first is None and second is None:
            break
        kind = classify(first, second)
        if kind is None:
            continue
        differences.append({
            "id": signature(step.call, kind, first, second),
            "suite": program.suite, "case": program.name, "origin": program.origin,
            "step": index, "call": step.call, "text": step.text, "kind": kind,
            "linux": visible(first), "scarlet": visible(second),
            "after": differences[0]["step"] if differences else None,
        })
        if kind == "stopped":
            stopped = True
            break
    ends = [end_state(result) for result in (linux, scarlet)]
    if ends[0] != ends[1] and not stopped:
        last = max((int(index) for index in scarlet["steps"]), default=-1)
        differences.append(end_difference(program, *ends) | {
            "step": last, "after": differences[0]["step"] if differences else None})
    elif stopped:
        differences[-1]["linux_end"], differences[-1]["scarlet_end"] = ends
    return differences


def end_state(result):
    if result["state"] != "done":
        return result["state"]
    status = result["status"]
    return f"signal {status & 127}" if status & 127 else f"exit {status >> 8}"


def end_difference(case, linux, scarlet):
    text = json.dumps([case.name, linux, scarlet])
    return {"id": hashlib.sha256(text.encode()).hexdigest()[:12], "suite": case.suite,
            "case": case.name, "origin": case.origin, "step": None, "call": "(end)",
            "text": "end of the case", "kind": "end", "linux": linux, "scarlet": scarlet,
            "after": None}


# ---- commands ----

LTP_LINE = re.compile(r"^(\S+?\.[ch]):\d+: (TPASS|TFAIL|TBROK|TCONF|TWARN): (.*)$")
VOLATILE = [
    (re.compile(r"0x[0-9a-f]+|\b[0-9a-f]{8,}\b"), "<hex>"),
    (re.compile(r"/tmp/w\d+"), "<cwd>"),
    (re.compile(r"/tmp/(LTP_\w+|ltp-\w+)"), "<tmp>"),
    (re.compile(r"/dev/shm/ltp_\S+"), "<shm>"),
    (re.compile(r"\b[Pp][Ii][Dd][ =:]*\d+"), "pid <n>"),
]


def normalize(line):
    for pattern, replacement in VOLATILE:
        line = pattern.sub(replacement, line)
    return line.rstrip()


def ltp_verdicts(output):
    """LTP's results in order; informational lines and timings are dropped."""
    verdicts = []
    for line in output.splitlines():
        match = LTP_LINE.match(line)
        if match:
            verdicts.append((match.group(2), normalize(match.group(3))))
    return verdicts


def command_differences(command, linux, scarlet):
    differences = []

    def add(kind, first, second, text):
        name = json.dumps([command.name, kind, first, second])
        differences.append({
            "id": hashlib.sha256(name.encode()).hexdigest()[:12], "suite": command.suite,
            "case": command.name, "origin": command.origin, "step": None,
            "call": command.call, "text": text, "kind": kind, "linux": first, "scarlet": second,
            "after": differences[0]["text"] if differences else None})

    if command.style == "ltp":
        ours, theirs = (ltp_verdicts(result["output"]) for result in (scarlet, linux))
        for index, expected in enumerate(theirs):
            actual = ours[index] if index < len(ours) else None
            # The text of a pass names what was tested; of a failure, what went wrong.
            if actual is None or actual[0] != expected[0]:
                add("ltp", " ".join(expected), " ".join(actual) if actual else None,
                    f"result {index + 1}")
                if actual is None or actual[0] in ("TBROK", "TCONF"):
                    break
    else:
        first, second = ([normalize(line) for line in result["output"].splitlines()]
                         for result in (linux, scarlet))
        if command.style == "sorted":
            first, second = sorted(first), sorted(second)
        for index in range(max(len(first), len(second))):
            left = first[index] if index < len(first) else None
            right = second[index] if index < len(second) else None
            if left != right:
                add("output", left, right, f"output line {index + 1}")
                break
    ends = [end_state(result) for result in (linux, scarlet)]
    if ends[0] != ends[1]:
        add("end", *ends, "exit status")
    return differences


def differences(case, linux, scarlet):
    if linux["state"] in ("missing", "garbled") or scarlet["state"] in ("missing", "garbled"):
        states = f"linux {linux['state']}", f"scarlet {scarlet['state']}"
        return [end_difference(case, *states) | {"kind": "not-run"}]
    if hasattr(case, "steps"):
        return program_differences(case, linux, scarlet)
    return command_differences(case, linux, scarlet)
