#!/usr/bin/env python3
"""Find where Scarlet's Linux ABI differs from Linux, by running both."""

import argparse
from collections import Counter
from dataclasses import replace
import json
from pathlib import Path
import re
import shutil
import subprocess
import sys
import time

from abidiff import apps, compare, dsl, generate, guest, kernels, ltp, reduce, suites

HERE = Path(__file__).resolve().parent
EXPECTED = HERE / "expected.json"
SUITES = ("prog", "gen", "sweep", "apps", "replay", "ltp")
DEFAULT_SUITES = ["prog", "gen", "sweep", "apps", "replay"]
UAPI_NAMES = {}


def log(text):
    print(f"[abi-diff] {text}", file=sys.stderr, flush=True)


class Session:
    def __init__(self, args):
        self.args = args
        self.coverage = []
        self.arch = args.arch
        self.work = args.work.resolve()
        self.output = (args.output or self.work / "report").resolve()
        self.artifacts = self.work / "serial"
        self.artifacts.mkdir(parents=True, exist_ok=True)
        self.output.mkdir(parents=True, exist_ok=True)
        for old in sorted(self.artifacts.glob("serial-*.log"),
                          key=lambda path: path.stat().st_mtime)[:-40]:
            old.unlink()
        linux = kernels.reference_kernel(self.arch, self.work, args.linux_kernel)
        if args.kernel:
            image = args.kernel.resolve()
        elif args.no_build:
            image = self.work / f"kernel-{self.arch}/Image"
            if not image.is_file():
                raise RuntimeError(f"{image} does not exist; run without --no-build")
        else:
            log("building the Scarlet kernel")
            image = kernels.build_scarlet(self.arch, self.work, args.offline)
        self.linux = guest.Target("linux", self.arch, linux, kernels.digest(linux),
                                  self.work / "cache")
        self.scarlet = guest.Target("scarlet", self.arch, image, kernels.digest(image),
                                    self.work / "cache")

    def run(self, programs, commands=(), fresh=False):
        linux, scarlet = (replace(target, cache=None) if fresh else target
                          for target in (self.linux, self.scarlet))
        both = guest.run_both(linux, scarlet, programs, commands,
                              artifacts=self.artifacts, jobs=self.args.jobs)
        return list(zip(*both))


def header_names(arch):
    """System call names by number, from the cross compiler's UAPI headers."""
    if not UAPI_NAMES:
        text = subprocess.run([guest.compiler(arch), "-E", "-dM", "-include",
                               "asm/unistd.h", "-x", "c", "/dev/null"],
                              capture_output=True, text=True, check=True).stdout
        names = dict(re.findall(r"#define (__NR\w*?_\w+) (\S+)", text))
        for name, value in names.items():
            if name.startswith("__NR_") and names.get(value, value).isdigit():
                UAPI_NAMES[int(names.get(value, value))] = name[5:]
    return UAPI_NAMES


def unique(differences):
    """One entry per divergence: the program where it is first, then earliest."""
    best = {}
    for item in differences:
        rank = (item["after"] is not None, item["step"] or 0)
        if item["id"] not in best or rank < best[item["id"]][0]:
            best[item["id"]] = (rank, item)
    return [item for _, item in best.values()]


def load_expected():
    if not EXPECTED.is_file():
        return {}
    return {entry["id"]: entry for entry in json.loads(EXPECTED.read_text())["expected"]}


def collect(session, cases, outcomes):
    differences = []
    names = header_names(session.arch)
    for case, (linux, scarlet) in zip(cases, outcomes):
        found = compare.differences(case, linux, scarlet)
        missing = sorted({line.rsplit(" ", 1)[1] for line in scarlet["log"]
                          if line.startswith("Invalid Syscall number")}, key=int)
        for item in found:
            if missing:
                item["scarlet_missing_syscalls"] = [names.get(int(number), number)
                                                    for number in missing]
            if item["kind"] in ("end", "not-run", "stopped"):
                item["scarlet_log"] = [line for line in scarlet["log"]
                                       if "kernel stack" not in line.lower()][-12:]
        differences += found
    return differences


def confirm(session, cases, differences):
    """Run the differing cases again; what does not repeat is reported as flaky."""
    names = {item["case"] for item in differences}
    chosen = [case for case in cases if case.name in names]
    programs = [case for case in chosen if hasattr(case, "steps")]
    commands = [case for case in chosen if not hasattr(case, "steps")]
    outcomes = session.run(programs, commands, fresh=True)
    again = {(item["case"], item["id"])
             for item in collect(session, programs + commands, outcomes)}
    for item in differences:
        item["flaky"] = (item["case"], item["id"]) not in again
    return [item for item in differences if not item["flaky"]], \
           [item for item in differences if item["flaky"]]


def handler_of(names, call):
    for name, handler in names.values():
        if name.lower() == call.replace("_", "").lower() or \
                handler.rsplit("_", 1)[-1].lower() == call.replace("_", "").lower() or \
                handler.endswith(f"sys_{call}"):
            return handler
    return None


def write_report(session, cases, unique_items, flaky, reductions, started):
    names = suites.syscall_names()
    expected = load_expected()
    entries = []
    minimal = {item.wanted["id"]: item for item in reductions}
    repro = session.output / "repro"
    shutil.rmtree(repro, ignore_errors=True)
    repro.mkdir()
    for item in unique_items:
        entry = {key: value for key, value in item.items() if key != "flaky"}
        entry["handler"] = handler_of(names, item["call"])
        if item["id"] in expected:
            entry["expected"] = expected[item["id"]]["reason"]
        reduction = minimal.get(item["id"])
        if reduction:
            entry["reduced"] = reduction.reproduced
            if reduction.reproduced:
                program = reduction.program
                program.name = item["id"]
                entry["reproducer"] = [step.text for step in program.steps]
                (repro / f"{item['id']}.prog").write_text(program.text())
                (repro / f"{item['id']}.c").write_text(
                    reduce.as_c(program, item, guest.compiler(session.arch)))
        entries.append(entry)
    order = {"unimplemented": 0, "stopped": 1, "end": 1}
    entries.sort(key=lambda entry: ("expected" in entry, order.get(entry["kind"], 2),
                                    entry["call"], entry["case"]))
    fresh = [entry for entry in entries if "expected" not in entry]
    report = {
        "schema": 1, "arch": session.arch,
        "linux": session.linux.digest, "scarlet": session.scarlet.digest,
        "suites": session.args.suite, "elapsed_seconds": round(time.monotonic() - started, 1),
        "summary": {
            "cases": len(cases), "differing_cases": len({item["case"] for item in entries}),
            "calls": sum(len(case.steps) for case in cases if hasattr(case, "steps")),
            "differences": len(fresh), "expected": len(entries) - len(fresh),
            "flaky": len(flaky), "kinds": dict(Counter(entry["kind"] for entry in fresh)),
        },
        # What the "gen" programs cover completely (before --only).
        "coverage": session.coverage,
        "cases": sorted(case.name for case in cases),
        "differences": entries, "flaky": flaky,
    }
    (session.output / "report.json").write_text(json.dumps(report, indent=1) + "\n")
    (session.output / "report.md").write_text(markdown(report))
    return report


def show(value):
    if isinstance(value, dict):
        text = str(value.get("ret"))
        return text + (f" {json.dumps(value['data'])}" if value.get("data") else "")
    return str(value)


def markdown(report):
    summary = report["summary"]
    lines = ["# Linux ABI differences", "",
             f"{summary['cases']} cases, {summary['calls']} direct calls: "
             f"{summary['differences']} differences, {summary['expected']} expected, "
             f"{summary['flaky']} flaky.", "",
             "| ID | Kind | Call | Linux | Scarlet | Handler |", "|---|---|---|---|---|---|"]
    for entry in report["differences"]:
        if "expected" in entry:
            continue
        cells = [f"`{entry['id']}`", entry["kind"], f"`{entry['text']}`",
                 show(entry["linux"])[:160], show(entry["scarlet"])[:160],
                 f"`{entry['handler']}`" if entry["handler"] else ""]
        lines.append("| " + " | ".join(cell.replace("|", "\\|") for cell in cells) + " |")
    return "\n".join(lines) + "\n"


def compare_with(report, path):
    """What a change fixed and what it broke, against an earlier report."""
    before = json.loads(Path(path).read_text())
    old = {entry["id"]: entry for entry in before["differences"]}
    new = {entry["id"]: entry for entry in report["differences"]}
    ran = set(report["cases"])
    known = set(before["cases"])
    flaky = {item["id"] for item in report["flaky"]}
    return {
        "fixed": [entry for key, entry in old.items()
                  if key not in new and key not in flaky and entry["case"] in ran],
        "new": [entry for key, entry in new.items() if key not in old and entry["case"] in known],
        "remaining": len(set(old) & set(new)),
    }


def recorded(session, names):
    """The app suite's calls, recorded on Linux, as programs."""
    commands = [replace(command, trace=True)
                for command in suites.apps(apps.busybox(session.arch, session.work))]
    results = guest.run(session.linux, [], commands, artifacts=session.artifacts,
                        jobs=session.args.jobs)
    programs, skipped = [], Counter()
    for command, result in zip(commands, results):
        program, missed = apps.replay(command, result, names)
        skipped.update(missed)
        if program:
            programs.append(program)
    if skipped:
        log("not replayed: " + ", ".join(f"{text} ({count})"
                                         for text, count in skipped.most_common()))
    return programs


def select(session):
    args, work = session.args, session.work
    cases = []
    for suite in args.suite:
        if suite == "prog":
            cases += suites.programs()
        elif suite == "gen":
            made, session.coverage = generate.programs(HERE / "models")
            cases += made
        elif suite == "sweep":
            cases += suites.sweep(header_names(args.arch))
        elif suite == "ltp":
            cases += ltp.commands(ltp.build(args.arch, work, log))
        elif suite == "apps":
            cases += suites.apps(apps.busybox(args.arch, work))
        elif suite == "replay":
            cases += recorded(session, header_names(args.arch))
    return suites.matching(cases, args.only)


def command_run(args):
    started = time.monotonic()
    baseline = args.baseline
    session = Session(args)
    if baseline:
        # The report may be the one this run replaces.
        saved = session.work / "baseline.json"
        if Path(baseline).resolve() != saved:
            shutil.copyfile(baseline, saved)
        baseline = saved
    if args.programs:
        cases = [program for path in args.programs
                 for program in dsl.parse_programs(path.read_text(), path.name)]
    else:
        cases = select(session)
    if not cases:
        raise RuntimeError("no case matches")
    log(f"{len(cases)} cases")
    programs = [case for case in cases if hasattr(case, "steps")]
    commands = [case for case in cases if not hasattr(case, "steps")]
    cases = programs + commands
    outcomes = session.run(programs, commands)
    differences = collect(session, cases, outcomes)
    log(f"{len(differences)} differing results; confirming")
    flaky = []
    if differences and not args.no_confirm:
        differences, flaky = confirm(session, cases, differences)
    items = unique(differences)
    reductions = []
    if args.reduce and items:
        by_name = {case.name: case for case in programs}
        wanted = [(by_name[item["case"]], item) for item in items
                  if item["case"] in by_name and item["step"] is not None and item["step"] >= 0]
        reductions = reduce.reduce(wanted, session.run, log)
    report = write_report(session, cases, items, flaky, reductions, started)
    summary = report["summary"]
    print(json.dumps(summary, indent=1))
    print(f"Report: {session.output / 'report.json'}")
    status = 1 if summary["differences"] else 0
    if baseline:
        change = compare_with(report, baseline)
        for label in ("fixed", "new"):
            for entry in change[label]:
                print(f"{label}: {entry['id']} {entry['text']}: "
                      f"linux {show(entry['linux'])}, scarlet {show(entry['scarlet'])}")
        print(f"{len(change['fixed'])} fixed, {len(change['new'])} new, "
              f"{change['remaining']} remaining")
        status = 1 if change["new"] else 0
    return status


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--arch", choices=sorted(guest.ARCHES), default="aarch64")
    parser.add_argument("--work", type=Path, default=kernels.REPO / "target/abi-diff",
                        help="build products, downloads and caches")
    parser.add_argument("--output", type=Path, help="report directory (default: WORK/report)")
    parser.add_argument("--kernel", type=Path, help="a Scarlet Linux boot Image to test")
    parser.add_argument("--no-build", action="store_true", help="test the Image built last")
    parser.add_argument("--offline", action="store_true", help="build without network access")
    parser.add_argument("--linux-kernel", type=Path, help="reference Image to use")
    parser.add_argument("--jobs", type=int, default=2, help="guests per kernel at a time")
    parser.add_argument("--suite", action="append", choices=SUITES,
                        help="repeatable (default: all but ltp)")
    parser.add_argument("--only", action="append", metavar="REGEX", help="cases to run")
    parser.add_argument("--programs", type=Path, nargs="+", metavar="FILE",
                        help="run these .prog files instead, such as a report's repro/*.prog")
    parser.add_argument("--reduce", action="store_true", help="write minimal reproducers")
    parser.add_argument("--no-confirm", action="store_true", help="do not run differences twice")
    parser.add_argument("--baseline", type=Path, metavar="REPORT",
                        help="fail only on differences that this report.json does not have")
    args = parser.parse_args()
    args.suite = args.suite or DEFAULT_SUITES
    return command_run(args)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
        print(f"abi-diff: {error}", file=sys.stderr)
        sys.exit(2)
