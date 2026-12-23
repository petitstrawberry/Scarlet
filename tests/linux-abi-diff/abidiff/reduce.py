"""Shrink a diverging program to the calls its divergence needs.

A candidate is kept when its last call still differs in the same way. All
candidates of a round, over all programs, share one boot per kernel."""

from . import compare, dsl


def last_difference(program, linux, scarlet):
    found = [item for item in compare.program_differences(program, linux, scarlet)
             if item["kind"] != "end"]
    return found[-1] if found and found[-1]["step"] == len(program.steps) - 1 else None


def matches(program, wanted, linux, scarlet):
    """Whether the last step shows `wanted`, and nothing differs before it."""
    found = last_difference(program, linux, scarlet)
    if wanted["kind"] == "end":
        ends = compare.end_state(linux), compare.end_state(scarlet)
        return ends == (wanted["linux"], wanted["scarlet"])
    return found is not None and found["id"] == wanted["id"]


class Reduction:
    def __init__(self, program, difference):
        last = difference["step"]
        self.program = program.keep(range(last + 1), f"{program.name}.{difference['id']}")
        self.wanted = difference
        self.chunk = max(1, last)
        # A single call was already confirmed on its own.
        self.reproduced = self.finished = last == 0

    def candidates(self):
        """The program without each chunk of its earlier steps."""
        count = len(self.program.steps) - 1
        result, seen = [], set()
        if not self.reproduced:
            # First guess: the calls whose results the last one uses, alone or
            # with one other call. Most divergences need no more.
            base = self.program.needed({count})
            kept_sets = [range(count + 1), base,
                         *(base | self.program.needed({index}) for index in range(count))]
        else:
            kept_sets = [set(range(count + 1)) - self.program.with_dependents(
                range(start, min(count, start + self.chunk)))
                for start in range(0, count, self.chunk)]
        for kept in map(tuple, map(sorted, kept_sets)):
            smaller = len(kept) <= count or not self.reproduced
            if count in kept and smaller and kept not in seen:
                seen.add(kept)
                result.append(self.program.keep(kept))
        return result

    def update(self, candidates, outcomes):
        """Take the smallest candidate that still diverges, or cut finer."""
        good = [candidate for candidate, (linux, scarlet) in zip(candidates, outcomes)
                if matches(candidate, self.wanted, linux, scarlet)]
        if not self.reproduced:
            self.reproduced = bool(good)
            if good:
                self.program = min(good, key=lambda candidate: len(candidate.steps))
            self.chunk = max(1, len(self.program.steps) - 1)
            self.finished = not good or len(self.program.steps) == 1
            return
        if good:
            self.program = min(good, key=lambda candidate: len(candidate.steps))
            self.chunk = max(1, min(self.chunk, len(self.program.steps) - 1))
            self.finished = len(self.program.steps) == 1
        elif self.chunk == 1:
            self.finished = True
        else:
            self.chunk = (self.chunk + 1) // 2


def reduce(items, run, log=lambda text: None, rounds=24):
    """`items` are (program, difference); `run` takes programs, returns result pairs."""
    reductions = [Reduction(program, difference) for program, difference in items]
    for number in range(rounds):
        active = [item for item in reductions if not item.finished]
        if not active:
            break
        batches = [item.candidates() for item in active]
        flat = [candidate for batch in batches for candidate in batch]
        log(f"round {number + 1}: {len(active)} programs, {len(flat)} candidates")
        outcomes = run(flat) if flat else []
        position = 0
        for item, batch in zip(active, batches):
            item.update(batch, outcomes[position:position + len(batch)])
            position += len(batch)
    return reductions


HEADER = """/* Reproduces difference {id}: {text}
 * Linux:   {linux}
 * Scarlet: {scarlet}
 *
 * Build: {compiler} -static -nostdlib -ffreestanding -I tests/linux-abi-diff/guest \\
 *            tests/linux-abi-diff/guest/runner.c {name} -o init
 * The program runs as /init of either kernel (see README.md). */
"""


def as_c(program, difference, compiler):
    return HEADER.format(name=f"{difference['id']}.c", compiler=compiler,
                         **{key: difference[key] for key in ("id", "text", "linux", "scarlet")}
                         ) + dsl.generate([program])
