#!/usr/bin/env python3
"""Cover the closing summary of `scripts/gates.sh`: a red step's own last lines, not just its name.

The daemon keeps only the last 4096 bytes of a red gate's output for the node that must answer it
(`GATE_OUTPUT_TAIL` in `core/src/job.rs`). Job 27, 2026-09-14: `core: fmt` failed first and the
full `core: test` step then printed about a megabyte, so the retry saw `core: fmt` only as a name in
the summary's list and never rustfmt's diff. Beside an unrelated flaky test it concluded the red was
not its own, left the file unformatted, and the second gate failed on fmt again. The summary now
repeats each red step's last lines under its label, and this is what holds it there.

Sources the real `scripts/gates.sh` — it returns before its gate groups when sourced — and drives
its `run` with fake steps, so nothing here compiles, formats or tests anything.

**Under a POSIX bash, never the `bash` on PATH on Windows.** There that name is
`C:\\Windows\\System32\\bash.exe`, WSL: another operating system, which would run the fake steps
somewhere else entirely or not at all. `GIT_BASH` overrides the search.

Run:  python scripts/test-gates-summary.py
"""

import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GATES = ROOT / "scripts" / "gates.sh"
TAIL = 4096  # GATE_OUTPUT_TAIL in core/src/job.rs


def posix_bash() -> str:
    override = os.environ.get("GIT_BASH")
    if override:
        return override
    if os.name != "nt":
        found = shutil.which("bash")
        if found:
            return found
        sys.exit("no bash on PATH")
    # Git's launcher, `<Git>/bin/bash.exe`, found from wherever `git` itself answers: `cmd/`,
    # `bin/` or `mingw64/bin/` under the same installation. The launcher rather than
    # `usr/bin/bash.exe` because it is what puts Git's `/usr/bin` on the PATH it hands on.
    candidates = []
    git = shutil.which("git")
    if git:
        here = Path(git).resolve().parent
        candidates += [folder / "bin" / "bash.exe" for folder in (here.parent, here.parent.parent)]
    candidates.append(Path("C:/Program Files/Git/bin/bash.exe"))
    for candidate in candidates:
        if candidate.is_file():
            return str(candidate)
    sys.exit("Git's bash.exe not found; set GIT_BASH to it (not the bash on PATH, which is WSL)")


BASH = posix_bash()


def drive(steps: str, workdir: Path, keep_going: bool = True, no_fail_fast: str = "") -> tuple[int, str]:
    """Source gates.sh, run `steps`, print the summary; return (status, stdout and stderr as one).

    One stream, the way the daemon reads a gate. `TMPDIR` points at `workdir/tmp` so the test can
    see whether the captures were cleaned up. `keep_going` runs every step past a red one: the
    summary tests need several red steps to summarise, and the gate stops at the first by default.
    """
    scratch = workdir / "tmp"
    scratch.mkdir()
    script = 'source "$1"\n' + steps + "\nprint_summary\n"
    try:
        done = subprocess.run(
            [BASH, "-c", script, "test-gates-summary", GATES.as_posix()],
            cwd=workdir,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            env=dict(os.environ, NUCLEOS_DEV_HOME=(workdir / "dev").as_posix(), TMPDIR=scratch.as_posix(),
                     NUCLEOS_GATE_KEEP_GOING="1" if keep_going else "0",
                     # Set on every drive: the gate that runs this file may itself have it on.
                     NUCLEOS_GATE_NO_FAIL_FAST=no_fail_fast),
            # Only a hung bash should hit this. Each drive forks bash, tee, tail and awk per step,
            # and Git-for-Windows fork emulation is slow on a loaded gate machine; there is no event
            # to wait on for a subprocess, so the bound is wide rather than tight. A fake step must
            # not fork per line of its output: that cost grows with the load.
            timeout=int(os.environ.get("GATES_SUMMARY_TIMEOUT", "600")),
        )
    except subprocess.TimeoutExpired as expired:
        # The verdict line comes last: the gate's summary keeps only a red step's last lines.
        partial = (expired.output or b"").decode("utf-8", errors="replace")[-600:]
        labels = ", ".join(re.findall(r'run "([^"]+)"', steps))
        raise AssertionError(
            f"partial output of the hung drive:\n{partial}\n"
            f"drive timed out after {expired.timeout}s, running: {labels}"
        ) from None
    left = list(scratch.iterdir())
    assert not left, f"captures left behind in TMPDIR: {left}"
    return done.returncode, done.stdout.decode("utf-8", errors="replace").replace("\r\n", "\n")


def summary_blocks(output: str) -> dict[str, list[str]]:
    """Each label the summary names, with the evidence lines indented under it, in order."""
    assert "\ngates FAILED:\n" in output, output[-2000:]
    summary = output.split("\ngates FAILED:\n", 1)[1]
    blocks: dict[str, list[str]] = {}
    label = None
    for line in summary.splitlines():
        if re.match(r"^ {2}\S", line):
            label = line[2:]
            blocks[label] = []
        elif line.startswith("      ") and label is not None:
            blocks[label].append(line[6:])
        else:
            raise AssertionError(f"a summary line that is neither label nor evidence: {line!r}")
    return blocks


STEPS = r"""
passing() { echo "passing step says hello"; echo "passing step says goodbye"; }
noisy() {
  for ((i = 1; i <= 500; i++)); do echo "noisy line $i"; done
  echo "noisy's own verdict" >&2
  return 3
}
quiet() { return 1; }
run "fake: passing" . passing
run "fake: noisy"   . noisy
run "fake: quiet"   . quiet
"""


def test_a_red_steps_own_lines_follow_its_name() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        status, output = drive(STEPS, Path(tmp))

    assert status == 1, (status, output[-2000:])

    # Streaming preserved: every line of every step, in order, and the verdict lines as they were.
    stream = output.split("\ngates FAILED:\n", 1)[0]
    positions = [stream.index(f"noisy line {i}\n") for i in range(1, 501)]
    assert positions == sorted(positions), "the noisy step's lines were reordered"
    assert "noisy's own verdict\n" in stream, "a step's stderr no longer reaches the gate's output"
    assert "passing step says hello\npassing step says goodbye\n" in stream, stream[:500]
    for line in ("ok   fake: passing", "FAIL fake: noisy", "FAIL fake: quiet"):
        assert f"\n{line}\n" in stream, f"missing {line!r}"
    assert stream.index("noisy's own verdict") < stream.index("FAIL fake: noisy")

    blocks = summary_blocks(output)
    assert list(blocks) == ["fake: noisy", "fake: quiet"], blocks
    noisy = blocks["fake: noisy"]
    assert noisy and noisy[-1] == "noisy's own verdict", f"the noisy step's evidence: {noisy}"
    assert "noisy line 500" in noisy and "noisy line 1" not in noisy, noisy
    assert len(noisy) <= 12, noisy
    # The quiet step gets its own (empty) evidence, never the noisy step's leftovers.
    assert blocks["fake: quiet"] == ["(no output)"], blocks["fake: quiet"]
    assert "passing step says" not in output.split("\ngates FAILED:\n", 1)[1]


def test_three_red_steps_fit_well_inside_the_daemons_tail() -> None:
    # Long lines on purpose: 300 bytes each, so the width cut and the per-step budget both bind.
    # The padding is built once, by the builtin: a `$(...)` per line is 900 forks.
    padding = "printf -v xs 'x%.0s' {1..280}\nprintf -v ys 'y%.0s' {1..280}\n"
    steps = padding + "\n".join(
        f"""step_{name}() {{
  for ((i = 1; i <= 300; i++)); do printf '{name} line %04d %s\\n' "$i" "$xs"; done
  printf '{name} final %s\\n' "$ys"
  return 1
}}
run "fake: {name}" . step_{name}"""
        for name in ("fmt", "clippy", "test")
    )
    with tempfile.TemporaryDirectory() as tmp:
        status, output = drive(steps, Path(tmp))

    assert status == 1, (status, output[-2000:])
    summary = output.split("\ngates FAILED:\n", 1)[1]
    size = len(summary.encode("utf-8"))
    assert size < 3072, f"the summary of three red steps is {size} bytes"

    blocks = summary_blocks(output)
    assert list(blocks) == ["fake: fmt", "fake: clippy", "fake: test"], list(blocks)
    for name, evidence in blocks.items():
        assert evidence and evidence[-1].startswith(name.split(": ")[1] + " final "), (name, evidence)
        assert all(len(line) <= 200 for line in evidence), (name, [len(line) for line in evidence])

    # And the property the whole change is for, read the way the daemon reads it.
    tail = output.encode("utf-8")[-TAIL:].decode("utf-8", errors="replace")
    for name in ("fmt", "clippy", "test"):
        assert f"  fake: {name}\n" in tail, f"fake: {name} is not in the last {TAIL} bytes"
        assert f"      {name} final y" in tail, f"fake: {name}'s last line is not in the last {TAIL} bytes"


def test_failing_test_names_survive_a_long_tail() -> None:
    # Ticket #667: `node --test` prints the failing names far above the kept tail.
    steps = r"""
nodetest() {
  echo "✖ parses refs (1.2ms)"
  echo "not ok 2 - TAP style failure"
  for ((i = 1; i <= 300; i++)); do echo "ok filler $i"; done
  echo "✖ failing tests:"
  echo "✖ parses refs (1.2ms)"
  echo "fail 2"
  return 1
}
run "site: test" . nodetest
"""
    with tempfile.TemporaryDirectory() as tmp:
        status, output = drive(steps, Path(tmp))
    assert status == 1, (status, output[-2000:])
    evidence = summary_blocks(output)["site: test"]
    assert evidence[0] == "✖ parses refs", evidence
    assert evidence[1] == "not ok TAP style failure", evidence
    assert evidence.count("✖ parses refs") == 1 and "✖ failing tests:" in evidence[2:], evidence
    assert "✖ parses refs (1.2ms)" in evidence[2:], evidence  # the tail itself is untouched
    assert evidence[-1] == "fail 2" and len(evidence) <= 12, evidence
    assert sum(len(line) + 7 for line in evidence) <= 800, evidence


def test_a_green_run_says_so_and_exits_zero() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        status, output = drive('run "fake: fine" . true', Path(tmp))
    assert status == 0, (status, output)
    assert "\nok   fake: fine\n" in output and output.endswith("\nall gates green.\n"), output
    assert "gates FAILED" not in output, output


def test_the_gate_stops_at_its_first_red_step() -> None:
    # 2026-10-08: a gate that kept going ran a 36-minute suite after clippy was already red.
    with tempfile.TemporaryDirectory() as tmp:
        status, output = drive(STEPS + 'run "fake: after" . passing\n', Path(tmp), keep_going=False)
    assert status == 1, (status, output[-2000:])
    assert "noisy line 500" in output and "noisy's own verdict" in output, output[-2000:]
    assert "\nskip fake: quiet\n" in output and "\nskip fake: after\n" in output, output[-2000:]
    assert "FAIL fake: quiet" not in output, output[-2000:]
    summary = output.split("\ngates FAILED:\n", 1)[1]
    red, skipped = summary.split("\nnot run, after the first red step:\n", 1)
    assert red.startswith("  fake: noisy\n"), red
    assert skipped == "  fake: quiet\n  fake: after\n", skipped


def test_a_red_step_keeps_its_full_log() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        status, output = drive(STEPS, Path(tmp))
        match = re.search(r"^full log: (.+)$", output, re.M)
        assert match, output[-2000:]
        assert output.count("full log: ") == 2, "one line per red step"
        text = Path(match.group(1).strip()).read_text(encoding="utf-8")
        assert "noisy line 1\n" in text and "noisy line 500\n" in text, text[:200]
        assert "noisy's own verdict" in text
        root = Path(tmp) / "dev" / "scratch" / "gate-logs"
        green, red = list(root.glob("*.log")), list((root / "failed").glob("*.log"))
        assert (len(green), len(red)) == (1, 2), (green, red)


def test_a_steps_log_fills_while_the_step_runs() -> None:
    # A step that hangs is killed from outside and never reaches `save_log`: what it printed must
    # already be on disk. The step reads its own log; `tee` may lag, so it polls, bounded.
    steps = r"""
looking() {
  echo "printed before the hang"
  for ((i = 0; i < 100; i++)); do
    if grep -qx 'printed before the hang' "$NUCLEOS_DEV_HOME"/scratch/gate-logs/running/*-fake__looking.log 2>/dev/null; then
      echo seen-while-running; return 0
    fi
    sleep 0.1
  done
  return 1
}
run "fake: looking" . looking
"""
    with tempfile.TemporaryDirectory() as tmp:
        status, output = drive(steps, Path(tmp))
        assert status == 0 and "\nseen-while-running\n" in output, (status, output[-2000:])
        root = Path(tmp) / "dev" / "scratch" / "gate-logs"
        # Once the step ends, its log is where it always was and the running copy is gone.
        assert not list((root / "running").glob("*.log")), list((root / "running").iterdir())
        (kept,) = root.glob("*.log")
        assert "printed before the hang\n" in kept.read_text(encoding="utf-8")


def test_old_logs_are_pruned_to_forty() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        logs = Path(tmp) / "dev" / "scratch" / "gate-logs"
        logs.mkdir(parents=True)
        for i in range(60):
            (logs / f"2000010100{i:04d}Z-1-old.log").write_text("x")
        drive('run "fake: fine" . true', Path(tmp))
        assert len(list(logs.glob("*.log"))) == 40


def test_green_logs_never_rotate_a_red_one_away_and_red_ones_are_bounded_too() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        failed = Path(tmp) / "dev" / "scratch" / "gate-logs" / "failed"
        failed.mkdir(parents=True)
        (failed / "20000101000000Z-1-old.log").write_text("the diagnostic")
        for i in range(60):
            (failed.parent / f"2001010100{i:04d}Z-1-old.log").write_text("x")
        drive('run "fake: fine" . true', Path(tmp))
        assert (failed / "20000101000000Z-1-old.log").read_text() == "the diagnostic"
    with tempfile.TemporaryDirectory() as tmp:
        failed = Path(tmp) / "dev" / "scratch" / "gate-logs" / "failed"
        failed.mkdir(parents=True)
        for i in range(60):
            (failed / f"2000010100{i:04d}Z-1-old.log").write_text("x")
        drive('run "fake: red" . false', Path(tmp))
        assert len(list(failed.glob("*.log"))) == 40


def test_a_broker_queue_timeout_exits_75_unless_a_step_really_failed() -> None:
    steps = 'unadmitted() { return 75; }\npassing() { echo hi; }\n'
    # Only a 75: the gate stops launching steps and exits 75 so the unit is requeued.
    with tempfile.TemporaryDirectory() as tmp:
        status, output = drive(steps + 'run "fake: queued" . unadmitted\nrun "fake: after" . passing\n', Path(tmp))
    assert status == 75, (status, output[-2000:])
    assert "\nskip fake: after\n" in output and "FAIL fake: queued" not in output, output[-2000:]
    assert "\n  fake: queued\n" in output and "gates FAILED" not in output, output[-2000:]
    # A real red beats a "not run": exit 1, the 75 step listed as not run rather than failed.
    with tempfile.TemporaryDirectory() as tmp:
        status, output = drive(steps + 'run "fake: red" . false\nrun "fake: queued" . unadmitted\n', Path(tmp))
    assert status == 1, (status, output[-2000:])
    assert "not run (broker queue timeout):\n  fake: queued\n" in output, output[-2000:]
    assert "FAIL fake: queued" not in output, output[-2000:]


# vitest 4's report, as its `printUnhandledErrors` and `reportTestSummary` write it.
START = "Error: [vitest-pool]: Timeout starting forks runner."
RESPOND = "Error: [vitest-pool-runner]: Timeout waiting for worker to respond"
WRAPPED = ("Error: [vitest-pool]: Failed to start forks worker for test files C:/x/docs-link.test.ts.\n"
           " ❯ Pool.schedule node_modules/vitest/dist/chunks/cli-api.js:1:1\n\n"
           "Caused by: " + RESPOND)


def banner(title: str, colour: bool) -> str:
    if colour:
        return f"\x1b[31m⎯⎯⎯⎯\x1b[1m\x1b[41m {title} \x1b[49m\x1b[22m⎯⎯⎯⎯\x1b[39m"
    return f"⎯⎯⎯⎯ {title} ⎯⎯⎯⎯"


def report(errors: list[str], tests: str = "5156 passed (5156)", colour: bool = False,
           kind: str = "Unhandled Error", before: str = "") -> str:
    plural = "s" if len(errors) > 1 else ""
    paint = (lambda text: f"\x1b[31m\x1b[1m{text}\x1b[22m\x1b[39m") if colour else (lambda text: text)
    lines = [before, banner("Unhandled Errors", colour), "",
             paint(f"Vitest caught {len(errors)} unhandled error{plural} during the test run."),
             "This might cause false positive tests."]
    for error in errors:
        head, _, rest = error.partition("\n")
        lines += ["", banner(kind, colour), paint(head), rest]
    lines += ["⎯" * 40, "", paint(" Test Files ") + " 441 passed (441)", paint("      Tests ") + " " + tests,
              paint("     Errors ") + f" {len(errors)} error{plural}", "   Start at  10:00:00", ""]
    return "\n".join(lines) + "\n"


def drive_suite(runs: list[tuple[int, str]], exported: str = "8") -> tuple[int, str, int]:
    """Run a fake `shell: test` whose n-th call prints and exits as `runs[n]`; also count the calls."""
    steps = f"""export VITEST_MAX_WORKERS={exported}
unset NUCLEOS_HEAVY_FULL
suite() {{
  echo x >> calls
  n="$(grep -c x calls)"
  echo "call $n workers=${{VITEST_MAX_WORKERS-unset}} full=${{NUCLEOS_HEAVY_FULL-unset}}"
  cat "out$n"
  return "$(cat "status$n")"
}}
run "shell: test" . suite
echo "after workers=${{VITEST_MAX_WORKERS-unset}} full=${{NUCLEOS_HEAVY_FULL-unset}}"
"""
    with tempfile.TemporaryDirectory() as tmp:
        for n, (code, text) in enumerate(runs, 1):
            (Path(tmp) / f"out{n}").write_bytes(text.encode("utf-8"))
            (Path(tmp) / f"status{n}").write_bytes(str(code).encode())
        status, output = drive(steps, Path(tmp))
        calls = len((Path(tmp) / "calls").read_text().split())
    return status, output, calls


def test_start_timeouts_alone_are_retried_once_and_the_retry_decides() -> None:
    green = (0, "suite passed\n")
    for colour in (False, True):
        red = (1, report([START, RESPOND, WRAPPED], colour=colour))
        status, output, calls = drive_suite([red, green])
        assert (status, calls) == (0, 2), (colour, status, calls, output[-3000:])
        assert "\ncall 1 workers=8 full=unset\n" in output, output[:500]
        assert "\ncall 2 workers=2 full=1\n" in output, output[-1000:]
        assert "\nretry shell: test: " in output and "this verdict is from a retry" in output, output[-1000:]
        assert "\nafter workers=8 full=unset\n" in output, "the retry's settings leaked: " + output[-500:]
        assert output.count("full log: ") == 1, "the first run's log is kept"

    red = (1, report([START]))
    # The second result decides, whatever it is, and there is no third run.
    status, output, calls = drive_suite([red, red])
    assert (status, calls) == (1, 2), (status, calls, output[-2000:])
    assert "\nFAIL shell: test\n" in output, output[-2000:]
    status, output, calls = drive_suite([red, (75, "queue timeout\n")])
    assert (status, calls) == (75, 2), (status, calls, output[-2000:])
    # An exported single worker is not raised.
    status, output, calls = drive_suite([red, green], exported="1")
    assert "\ncall 2 workers=1 full=1\n" in output, output[-1000:]


def test_any_other_red_is_not_retried() -> None:
    cases = {
        "a failed test": report([START], tests="1 failed | 5155 passed (5156)"),
        "a failed test, in colour": report([START], tests="\x1b[31m1 failed\x1b[39m | 5155 passed", colour=True),
        "a failed suite": report([START], before=banner("Failed Suites 1", False)),
        "another error beside a timeout": report([START, "TypeError: x is not a function"]),
        "a worker that crashed": report([WRAPPED.replace(RESPOND, "Error: Worker exited unexpectedly")]),
        "a wrapper with no cause": report([WRAPPED.split("\n")[0]]),
        "a timeout thrown by a test": report([RESPOND], kind="Uncaught Exception"),
        "a report cut short": report([START]).split(" Test Files ")[0],
        "an error the report counts but does not show": report([START]).replace("caught 1 ", "caught 2 "),
        "no report at all": START + "\n",
    }
    for name, text in cases.items():
        status, output, calls = drive_suite([(1, text), (0, "must not run\n")])
        assert (status, calls) == (1, 1), (name, status, calls, output[-2000:])
        assert "\nretry " not in output, (name, output[-2000:])
    # A green run is never repeated.
    status, output, calls = drive_suite([(0, report([START])), (1, "must not run\n")])
    assert (status, calls) == (0, 1), (status, calls, output[-2000:])


SPAWN = ("        START [   0.000s] nucleos-daemon::bin/nucleos-core a::b\n"
         "     EXECFAIL [   0.001s] nucleos-daemon::bin/nucleos-core a::b\n"
         "  error: error spawning child process\n"
         "    caused by: The system cannot find the file specified. (os error 2)\n")


def nextest_report(body: str = SPAWN, summary: str = "Summary [  9.0s] 15228 tests run: 14089 passed, "
                   "30 exec failed, 1109 not run") -> str:
    return "Starting 15228 tests\n" + body + "\n------------\n" + summary + "\nerror: test run failed\n"


def drive_step(label: str, runs: list[tuple[int, str]]) -> tuple[int, str, int]:
    steps = f"""suite() {{
  echo x >> calls
  n="$(grep -c x calls)"
  cat "out$n"
  return "$(cat "status$n")"
}}
run "{label}" . suite
"""
    with tempfile.TemporaryDirectory() as tmp:
        for n, (code, text) in enumerate(runs, 1):
            (Path(tmp) / f"out{n}").write_bytes(text.encode("utf-8"))
            (Path(tmp) / f"status{n}").write_bytes(str(code).encode())
        status, output = drive(steps, Path(tmp))
        calls = len((Path(tmp) / "calls").read_text().split())
    return status, output, calls


def test_vanished_test_executables_alone_are_retried_once_with_a_diagnosis() -> None:
    green = (0, "suite passed\n")
    for label in ("core: test", "core: invariants"):
        status, output, calls = drive_step(label, [(100, nextest_report()), green])
        assert (status, calls) == (0, 2), (label, status, calls, output[-2000:])
        assert "\ndiagnosis: target dir: " in output and "\nretry " + label + ": " in output, output[-2000:]
        assert "this verdict is from a retry" in output, output[-1000:]
    red = (100, nextest_report())
    status, output, calls = drive_step("core: test", [red, red])
    assert (status, calls) == (1, 2), (status, calls, output[-2000:])
    status, output, calls = drive_step("core: test", [red, (75, "queue timeout\n")])
    assert (status, calls) == (75, 2), (status, calls, output[-2000:])


def test_any_other_nextest_red_is_not_retried() -> None:
    fail = "        FAIL [   0.1s] nucleos-daemon::bin/nucleos-core a::c\n"
    cases = {
        "a failed test beside the spawn errors": nextest_report(SPAWN + fail, "Summary [ 9s] 5 tests run: 3 passed, 1 failed, 1 exec failed"),
        "a failed test hidden from the summary": nextest_report(SPAWN + fail),
        "a timeout": nextest_report(SPAWN + "     TIMEOUT [  60s] x::y\n"),
        "another os error": nextest_report(SPAWN.replace("(os error 2)", "(os error 5)")),
        "an os error 5 beside an os error 2": nextest_report(SPAWN + "caused by: Access is denied. (os error 5)\n"),
        "no spawn error": nextest_report("     FAIL [ 1s] x::y\n"),
        "no summary": "Starting 3 tests\n" + SPAWN,
        "a summary with no exec failures": nextest_report(summary="Summary [ 1s] 3 tests run: 3 passed"),
        "a compile error": nextest_report(SPAWN + "error[E0432]: unresolved import\n"),
        "a different step": nextest_report(),
    }
    for name, text in cases.items():
        label = "core: clippy" if name == "a different step" else "core: test"
        status, output, calls = drive_step(label, [(100, text), (0, "must not run\n")])
        assert calls == 1, (name, status, calls, output[-2000:])
        assert status != 0 and "\nretry " not in output, (name, output[-2000:])
    status, output, calls = drive_step("core: test", [(0, nextest_report()), (1, "must not run\n")])
    assert (status, calls) == (0, 1), (status, calls, output[-2000:])


COULD_NOT = "error: could not compile `nucleos-core` (lib)\n"
SCCACHE = ("   Compiling nucleos-core v0.1.0\n"
           "sccache: error: failed to execute compile\n"
           "sccache: caused by: error reading compile response from server\n"
           "sccache: caused by: Failed to read response header\n"
           "sccache: caused by: An existing connection was forcibly closed by the remote host. (os error 10054)\n"
           + COULD_NOT +
           "\nCaused by:\n  process didn't exit successfully: `sccache.exe rustc " + "--cfg x " * 60 +
           "` (exit code: 254)\n"
           "warning: build failed, waiting for other jobs to finish...\n"
           "error: command `cargo.exe test --no-run` exited with code 101\n")
RUSTC = ("error[E0432]: unresolved import `crate::gone`\n"
         " --> core/src/lib.rs:3:5\n"
         "  |\n"
         "3 | use crate::gone;\n"
         "\n")
FILLER = "".join(f"   Compiling filler{i} v1.0.0\n" for i in range(40))


def test_a_compile_failure_carries_its_diagnostic_above_the_untouched_tail() -> None:
    long_error = "error: second problem " + "z" * 300 + "\n --> core/src/b.rs:1:1\n\n"
    text = RUSTC + long_error + "error: third problem\n\n" + FILLER + COULD_NOT + "the last line\n"
    status, output, calls = drive_step("core: invariants", [(101, text), (0, "must not run\n")])
    assert (status, calls) == (1, 1), (status, calls, output[-3000:])
    evidence = summary_blocks(output)["core: invariants"]
    assert evidence[0] == "error[E0432]: unresolved import `crate::gone`", evidence
    assert " --> core/src/lib.rs:3:5" in evidence, evidence
    assert any(line.startswith("error: second problem") for line in evidence), evidence
    assert "error: third problem" not in evidence, evidence
    # The tail is all still there, after the diagnostic.
    assert evidence[-1] == "the last line" and "   Compiling filler39 v1.0.0" in evidence, evidence
    assert sum(len(line) + 7 for line in evidence) <= 1500, evidence

    # The sccache lines are found far above the tail too, and cargo's very long line is cut.
    status, output, _ = drive_step("fake: cargo", [(101, SCCACHE + FILLER)])
    evidence = summary_blocks(output)["fake: cargo"]
    assert "sccache: caused by: error reading compile response from server" in evidence, evidence
    assert all(len(line) <= 200 for line in evidence), evidence
    assert sum(len(line) + 7 for line in evidence) <= 1500, evidence


def test_only_the_first_compile_failure_gets_a_diagnostic_so_the_summary_stays_small() -> None:
    body = "".join(f"error: problem {i} " + "q" * 300 + "\n\n" for i in range(5)) + FILLER + COULD_NOT
    steps = "broken() { cat body; return 101; }\n" + "".join(
        f'run "fake: {name}" . broken\n' for name in ("one", "two", "three"))
    with tempfile.TemporaryDirectory() as tmp:
        (Path(tmp) / "body").write_bytes(body.encode())
        status, output = drive(steps, Path(tmp))
    assert status == 1, (status, output[-2000:])
    blocks = summary_blocks(output)
    assert blocks["fake: one"][0].startswith("error: problem 0 "), blocks
    for name in ("fake: two", "fake: three"):
        assert not any(line.startswith("error: problem") for line in blocks[name]), blocks[name]
    summary = output.split("\ngates FAILED:\n", 1)[1]
    assert len(summary.encode()) < TAIL, len(summary.encode())


def test_an_sccache_failure_alone_is_retried_once_and_the_retry_decides() -> None:
    red = (101, SCCACHE)
    for label in ("core: clippy", "core: invariants", "core: test"):
        status, output, calls = drive_step(label, [red, (0, "suite passed\n")])
        assert (status, calls) == (0, 2), (label, status, calls, output[-3000:])
        assert "\nretry " + label + ": " in output and "this verdict is from a retry" in output, output[-1000:]
        assert output.count("full log: ") == 1, "the first run's log is kept"
    status, output, calls = drive_step("core: test", [red, red, (0, "must not run\n")])
    assert (status, calls) == (1, 2), (status, calls, output[-2000:])
    status, output, calls = drive_step("core: test", [red, (75, "queue timeout\n")])
    assert (status, calls) == (75, 2), (status, calls, output[-2000:])


def test_a_real_compile_error_is_never_retried() -> None:
    cases = {
        "a rustc error code beside sccache's": ("core: test", 101, RUSTC + SCCACHE),
        "an error with no code": ("core: clippy", 101, "error: unused variable: `x`\n --> a.rs:1:1\n" + SCCACHE),
        "a short-format error": ("core: test", 101, "core/src/a.rs:1:1: error: bad\n" + SCCACHE),
        "previous errors": ("core: test", 101, SCCACHE + COULD_NOT.strip() + " due to 1 previous error\n"),
        "no sccache error": ("core: test", 101, COULD_NOT),
        "sccache failing for another reason": (
            "core: test", 101, "sccache: error: failed to execute compile\n"
            "sccache: caused by: No such file or directory\n" + COULD_NOT),
        "no compile failure": ("core: test", 101, SCCACHE.replace("could not compile", "did not finish")),
        "a broker queue timeout": ("core: test", 75, SCCACHE),
        "a different step": ("shell/src-tauri: test", 101, SCCACHE),
    }
    for name, (label, code, text) in cases.items():
        status, output, calls = drive_step(label, [(code, text), (0, "must not run\n")])
        assert calls == 1, (name, status, calls, output[-2000:])
        assert status != 0 and "\nretry " not in output, (name, output[-2000:])


FAKE_CARGO = """#!/bin/sh
[ "$1 $2" = "nextest --version" ] && exit "$FAKE_NO_NEXTEST"
echo "$*" >> "$FAKE_CALLS"
"""


def core_commands(no_fail_fast: str, nextest: bool, max_fail: str = "") -> list[str]:
    """Run the real `gates.sh core` against a fake `cargo`; the arguments of each test command."""
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        (work / "bin").mkdir()
        cargo = work / "bin" / "cargo"
        cargo.write_bytes(FAKE_CARGO.encode())
        cargo.chmod(0o755)
        calls = work / "calls"
        env = {key: value for key, value in os.environ.items()
               if not key.startswith("NUCLEOS_") and key != "CARGO_TARGET_DIR"}
        env.update(NUCLEOS_DEV_HOME=(work / "dev").as_posix(), NUCLEOS_HEAVY_MAIN=work.as_posix(),
                   NUCLEOS_HEAVY="0", NUCLEOS_BUILD_SLOTS="0", NUCLEOS_GATE_SKIP_CLIPPY="1",
                   NUCLEOS_GATE_NO_FAIL_FAST=no_fail_fast, FAKE_CALLS=calls.as_posix(),
                   # Both test commands: inline (the default) drops the `core: invariants` one.
                   NUCLEOS_GATE_WIRING_INLINE="0",
                   FAKE_NO_NEXTEST="0" if nextest else "1")
        if max_fail:
            env["NUCLEOS_GATE_MAX_FAIL"] = max_fail
        # The fake goes first inside bash: Git's launcher puts its own directories ahead of an
        # inherited search path.
        script = 'cd "$1" && fake="$(cd "$2" && pwd)" && PATH="$fake:$PATH" exec bash scripts/gates.sh core'
        done = subprocess.run([BASH, "-c", script, "core", ROOT.as_posix(), (work / "bin").as_posix()],
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=env, timeout=600)
        output = done.stdout.decode("utf-8", errors="replace")
        assert calls.is_file(), output[-3000:]
        found = [line for line in calls.read_text().splitlines()
                 if line.startswith(("test ", "nextest run "))]
    assert len(found) == 2, (found, output[-3000:])
    return found


def test_the_variable_selects_fail_fast_with_and_without_nextest() -> None:
    for line in core_commands("1", nextest=True):
        assert line.startswith("nextest run ") and "--max-fail=50" in line and "--no-fail-fast" not in line, line
    for line in core_commands("1", nextest=True, max_fail="7"):
        assert "--max-fail=7 " in line + " " and "--no-fail-fast" not in line, line
    for value in ("all", "0"):
        for line in core_commands("1", nextest=True, max_fail=value):
            assert line.startswith("nextest run ") and "--no-fail-fast" in line and "--max-fail" not in line, line
    for line in core_commands("1", nextest=True, max_fail="junk"):
        assert "--max-fail=50" in line, line
    for line in core_commands("", nextest=True, max_fail="7"):
        assert "--max-fail=1" in line and "--max-fail=7" not in line, line
    for line in core_commands("", nextest=True):
        assert line.startswith("nextest run ") and "--max-fail=1" in line and "--no-fail-fast" not in line, line
    for line in core_commands("1", nextest=False):
        assert line.startswith("test ") and "--no-fail-fast" in line.split(" -- ")[0], line
    for line in core_commands("", nextest=False):
        # Flags, not "fail": a path in the arguments may hold that word.
        assert line.startswith("test ") and "--no-fail-fast" not in line and "--max-fail" not in line, line


def drive_labelled(steps: list[tuple[str, int, str]], no_fail_fast: str = "1") -> tuple[int, str]:
    """One fake step per (label, exit status, output), stopping at the first red as a gate does."""
    with tempfile.TemporaryDirectory() as tmp:
        script = ""
        for n, (label, code, text) in enumerate(steps):
            (Path(tmp) / f"out{n}").write_bytes(text.encode("utf-8"))
            script += f's{n}() {{ cat out{n}; return {code}; }}\nrun "{label}" . s{n}\n'
        return drive(script, Path(tmp), keep_going=False, no_fail_fast=no_fail_fast)


def red_blocks(output: str) -> dict[str, list[str]]:
    """`summary_blocks` of the failed steps alone, without the "not run" sections after them."""
    return summary_blocks(output.split("\nnot run,", 1)[0])


def nx(status: str, test: str) -> str:
    return f"        {status} [   0.100s] nucleos-daemon::bin/nucleos-core {test}\n"


def panic(test: str, path: str) -> str:
    return f"    thread '{test}' (4242) panicked at {path}:12:5:\n    boom\n"


def test_failed_tests_are_grouped_by_file_else_by_module() -> None:
    text = (nx("FAIL", "a::tests::one") + panic("a::tests::one", "core\\src\\a.rs")
            + nx("TRY 1 FAIL", "a::tests::two") + panic("a::tests::two", "core\\src\\a.rs")
            + nx("TRY 2 FAIL", "a::tests::two")
            + nx("TRY 1 FAIL", "f::flaky") + nx("FLAKY 2/2", "f::flaky")
            + nx("TIMEOUT", "b::tests::slow") + nx("PASS", "b::tests::fine")
            + "test c::tests::three ... FAILED\ntest c::tests::ok ... ok\n"
            + "error: test run failed\n")
    status, output = drive_labelled([("core: test", 100, text)])
    assert status == 1, output[-2000:]
    evidence = red_blocks(output)["core: test"]
    assert evidence[:4] == ["failed tests: 4",
                            "in core/src/a.rs: a::tests::one, a::tests::two",
                            "in b::tests: slow",
                            "in c::tests: three"], evidence
    assert not any("more failed tests" in line for line in evidence), evidence

    # Unset, the summary is what it always was.
    status, output = drive_labelled([("core: test", 100, text)], no_fail_fast="")
    assert status == 1 and "failed tests:" not in output, output[-2000:]


def test_other_runners_name_their_failed_tests_too() -> None:
    text = (" FAIL  src/a.test.ts > suite > does it\n"
            "test at test/n.test.js:3:1\n✖ node case (1.2ms)\n"
            "--- FAIL: TestGo (0.00s)\n    g_test.go:9: nope\nFAIL\tsidecars/x\t0.1s\n")
    _, output = drive_labelled([("shell: test", 1, text)])
    evidence = red_blocks(output)["shell: test"]
    assert evidence[:4] == ["failed tests: 3", "in src/a.test.ts: suite > does it",
                            "in test/n.test.js: node case", "in g_test.go: TestGo"], evidence


def test_a_long_list_is_capped_and_fits_the_daemons_tail() -> None:
    def many(count: int, long: str) -> str:
        return "".join(nx("FAIL", f"area{i % 7}::{long}::case_{i:03d}") for i in range(count))

    skipped = [(f"sidecars/number-{i}: test", 0, "") for i in range(20)]
    for long in ("tests", "a_very_long_module_name_" * 6):
        status, output = drive_labelled(
            [("core: invariants", 100, many(45, long)), ("core: test", 100, many(200, long)), *skipped])
        assert status == 1, output[-2000:]
        summary = "\ngates FAILED:\n" + output.split("\ngates FAILED:\n", 1)[1]
        assert len(summary.encode("utf-8")) <= TAIL, len(summary.encode("utf-8"))
        blocks = red_blocks(output)
        for label, total in (("core: invariants", 45), ("core: test", 200)):
            evidence = blocks[label]
            assert evidence[0] == f"failed tests: {total}", evidence
            named = sum(len(line.split(": ", 1)[1].split(", ")) for line in evidence if line.startswith("in "))
            assert 0 < named <= 30, (named, evidence)
            assert f"... and {total - named} more failed tests not named" in evidence, evidence
            if long == "tests":
                assert named == 30, (named, evidence)


def test_red_invariant_tests_do_not_skip_core_test_but_a_compile_error_does() -> None:
    red = ("core: invariants", 100, nx("FAIL", "test_wiring::file_size"))
    after = [("core: test", 0, "suite ran\n"), ("fake: later", 0, "")]
    status, output = drive_labelled([red, *after])
    assert status == 1 and "\nok   core: test\n" in output and "\nskip fake: later\n" in output, output[-2000:]
    status, output = drive_labelled([red, *after], no_fail_fast="")
    assert "\nskip core: test\n" in output, output[-2000:]
    broken = ("core: invariants", 101, "error[E0432]: x\n" + COULD_NOT)
    status, output = drive_labelled([broken, *after])
    assert "\nskip core: test\n" in output, output[-2000:]
    status, output = drive_labelled([("core: clippy", 101, "error: x\n"), *after])
    assert "\nskip core: test\n" in output, output[-2000:]


def test_a_partial_pass_is_run_again_in_full_only_under_the_variable() -> None:
    steps = r"""
unset NUCLEOS_HEAVY_FULL
suite() {
  echo x >> calls
  echo "full=${NUCLEOS_HEAVY_FULL-unset}"
  if [ "${NUCLEOS_HEAVY_FULL:-}" = 1 ]; then echo "whole suite"; return "$(cat full-status)"; fi
  echo "heavy: PARTIAL pass - only 2 previously failing tests re-ran"
  return "$(cat first-status)"
}
run "core: test" . suite
echo "after full=${NUCLEOS_HEAVY_FULL-unset}"
"""

    def go(first: int, full: int, var: str) -> tuple[int, str, int]:
        with tempfile.TemporaryDirectory() as tmp:
            (Path(tmp) / "first-status").write_text(str(first))
            (Path(tmp) / "full-status").write_text(str(full))
            status, output = drive(steps, Path(tmp), no_fail_fast=var)
            return status, output, len((Path(tmp) / "calls").read_text().split())

    for full, want in ((0, 0), (1, 1), (75, 75)):
        status, output, calls = go(0, full, "1")
        assert (status, calls) == (want, 2), (full, status, calls, output[-2000:])
        assert "\nfull=1\nwhole suite\n" in output and "\nafter full=unset\n" in output, output[-2000:]
    status, output, calls = go(1, 0, "1")
    assert (status, calls) == (1, 1), ("a red narrowed run stays red", status, calls, output[-2000:])
    status, output, calls = go(0, 1, "")
    assert (status, calls) == (0, 1) and "note core: test: PARTIAL pass" in output, output[-2000:]


UNIQUE_KEY_SETS = ('{"unique_keys":[{"name":"migrations","paths":["core/migrations/*.sql"],'
                   '"key":"^(\\\\d+)_","compare":"numeric","kind":"timestamp","tool":"sqlx"}]}')


def test_a_key_collision_fails_first_and_the_suite_never_starts() -> None:
    # The 0427/0428 case: two files took number 0428.
    steps = f"""suite() {{ echo "suite ran"; }}
run "core: cheap check: unique keys" . unique_keys_check "{Path(sys.executable).as_posix()}"
[ -n "$failures" ] && unique_keys_red=1
run "core: test" . suite
"""
    for keep_going in (False, True):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=work, check=True)
            (work / ".gitignore").write_text("tmp/\ndev/\n")
            (work / ".nucleos" / "workflow").mkdir(parents=True)
            (work / ".nucleos" / "workflow" / "project.json").write_text(UNIQUE_KEY_SETS)
            (work / "core" / "migrations").mkdir(parents=True)
            for name in ("0427_a.sql", "0428_answer_check.sql", "0428_capacity_estimates.sql"):
                (work / "core" / "migrations" / name).write_text("-- sql\n")
            status, output = drive(steps, work, keep_going=keep_going)
        assert status == 1, (status, output[-2000:])
        for part in ("unique_keys `migrations`: key repeated `428` in ", "0428_answer_check.sql",
                     "0428_capacity_estimates.sql", "Recipe: timestamp ids"):
            assert part in output, (part, output[-2000:])
        assert "suite ran" not in output and "skip core: test" in output, output[-2000:]


def test_a_project_without_unique_keys_passes_the_check() -> None:
    steps = f'run "core: cheap check: unique keys" . unique_keys_check "{Path(sys.executable).as_posix()}"'
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        (work / ".nucleos" / "workflow").mkdir(parents=True)
        (work / ".nucleos" / "workflow" / "project.json").write_text('{"id": "x"}')
        status, output = drive(steps, work)
    assert status == 0, (status, output[-2000:])


if __name__ == "__main__":
    test_a_key_collision_fails_first_and_the_suite_never_starts()
    test_a_project_without_unique_keys_passes_the_check()
    test_the_variable_selects_fail_fast_with_and_without_nextest()
    test_failed_tests_are_grouped_by_file_else_by_module()
    test_other_runners_name_their_failed_tests_too()
    test_a_long_list_is_capped_and_fits_the_daemons_tail()
    test_red_invariant_tests_do_not_skip_core_test_but_a_compile_error_does()
    test_a_partial_pass_is_run_again_in_full_only_under_the_variable()
    test_a_compile_failure_carries_its_diagnostic_above_the_untouched_tail()
    test_only_the_first_compile_failure_gets_a_diagnostic_so_the_summary_stays_small()
    test_an_sccache_failure_alone_is_retried_once_and_the_retry_decides()
    test_a_real_compile_error_is_never_retried()
    test_green_logs_never_rotate_a_red_one_away_and_red_ones_are_bounded_too()
    test_start_timeouts_alone_are_retried_once_and_the_retry_decides()
    test_any_other_red_is_not_retried()
    test_vanished_test_executables_alone_are_retried_once_with_a_diagnosis()
    test_any_other_nextest_red_is_not_retried()
    test_a_broker_queue_timeout_exits_75_unless_a_step_really_failed()
    test_a_red_step_keeps_its_full_log()
    test_old_logs_are_pruned_to_forty()
    test_a_steps_log_fills_while_the_step_runs()
    test_a_red_steps_own_lines_follow_its_name()
    test_the_gate_stops_at_its_first_red_step()
    test_three_red_steps_fit_well_inside_the_daemons_tail()
    test_failing_test_names_survive_a_long_tail()
    test_a_green_run_says_so_and_exits_zero()
    print("gates summary: ok")
