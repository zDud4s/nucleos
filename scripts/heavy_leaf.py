#!/usr/bin/env python3
"""What a tree leaf may run through the heavy broker (`--agent leaf-<node>`), spec
2026-11-09-arvores-autonomia-design, S2 and S4.

S2: at most MAX_CHECKS `cargo check` runs per agent id, counted in `<state dir>/leaf-checks/<agent>`.
A run the broker never started (queue timeout, spawn failure) is given back.
S4: no `cargo test` / `cargo nextest`; the gate runs the tests.

A refusal happens before anything queues and exits EXIT_LEAF_REFUSED, never 75: it is a rule, not
load. Counting is fail-open: a count that cannot be read or written never blocks the command."""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path

LEAF_PREFIX = "leaf-"
MAX_CHECKS = 2
EXIT_LEAF_REFUSED = 77  # sysexits EX_NOPERM
# The broker's exits for a command it never ran: queue timeout and spawn failure.
_NOT_RUN = (75, 71)
_SHELLS = {"bash", "sh", "zsh", "cmd", "powershell", "pwsh"}

TESTS_REFUSED = (
    "heavy: refused. S4: a leaf does not run tests; the gate proves RED/GREEN — declare "
    "`red_expected: [...]` in the report\n")
CHECKS_SPENT = (
    "heavy: refused. S2: the limit of {limit} checks per leaf is spent ({agent}); nothing was "
    "compiled. Do not retry: close the node and let the gate check it\n")


def _name(token: str) -> str:
    name = token.replace("\\", "/").rsplit("/", 1)[-1].lower()
    return name[:-4] if name.endswith(".exe") else name


def cargo_subcommand(argv: list[str]) -> str | None:
    """The cargo subcommand `argv` runs, directly or inside a shell (`bash -c "..."`), else None.
    Other programs are never looked into: `python scripts/check_invariants.py` is not a check."""
    try:
        import heavy_classify

        _, rest = heavy_classify.split_env(list(argv))
        if rest and _name(rest[0]) in _SHELLS:
            rest = heavy_classify.classify(rest).cargo_argv
        if not rest or _name(rest[0]) != "cargo":
            return None
        i = heavy_classify._cargo_sub(rest[1:])
        return None if i is None else rest[1 + i]
    except Exception:
        return None


def _counter(directory: Path, agent: str) -> Path:
    return directory / "leaf-checks" / re.sub(r"[^A-Za-z0-9_.-]", "_", agent)


def _count(path: Path) -> int:
    try:
        return int(path.read_text(encoding="utf-8"))
    except FileNotFoundError:
        return 0


def gate(agent, argv: list[str], state_dir, run) -> int:
    """`run()` the broker for `argv`, unless a leaf limit refuses it. `state_dir` is the broker's
    function of that name. A nested broker call (under a token) is not counted twice."""
    if not agent or not agent.startswith(LEAF_PREFIX) or os.environ.get("NUCLEOS_HEAVY") == "0":
        return run()
    sub = cargo_subcommand(argv)
    if sub in ("test", "t", "nextest"):
        sys.stderr.write(TESTS_REFUSED)
        return EXIT_LEAF_REFUSED
    if sub not in ("check", "c") or os.environ.get("NUCLEOS_HEAVY_TOKEN"):
        return run()
    try:
        path = _counter(state_dir(), agent)
        spent = _count(path)
        if spent >= MAX_CHECKS:
            sys.stderr.write(CHECKS_SPENT.format(limit=MAX_CHECKS, agent=agent))
            return EXIT_LEAF_REFUSED
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(str(spent + 1), encoding="utf-8")
    except (OSError, ValueError):
        return run()
    code = run()
    if code in _NOT_RUN:
        try:
            path.write_text(str(max(0, _count(path) - 1)), encoding="utf-8")
        except (OSError, ValueError):
            pass
    return code
