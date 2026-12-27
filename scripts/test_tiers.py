#!/usr/bin/env python3
"""Test tiers: read the slow set and the per-test budget, and name fast tests that run over it.

The slow set is `[profile.fast].default-filter` of .config/nextest.toml; the budget is `budget_secs`
of .config/test-tiers.toml. Report only: nothing here changes a gate status or edits the list.

CLI:  test_tiers.py over-budget <captured nextest output>
"""
from __future__ import annotations

import re
import sys
import tomllib
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
NEXTEST_TOML = REPO / ".config" / "nextest.toml"
TIERS_TOML = REPO / ".config" / "test-tiers.toml"

_EXACT = re.compile(r"test\(=([^)\s]+)\)")
_MODULE = re.compile(r"test\(/\^([A-Za-z0-9_:]+)::/\)")
_MEDIAN = re.compile(r"^#\s+(\d+\.\d)\s+(\S+)\s*$")
_ANSI = re.compile(r"\x1b\[[0-9;]*m")
# `        PASS [   0.332s] (1/3) <binary-id> <test path>`; the counter is optional, and a retried test
# prints `TRY 2 PASS` and `FLAKY 2/2`. SLOW lines say `[> 60.000s]` and do not match.
_DONE = re.compile(
    r"^\s*(?:TRY \d+ )?(?:PASS|LEAK|FLAKY)(?:\s+\d+/\d+)?\s+\[\s*(\d+(?:\.\d+)?)s\]\s+"
    r"(?:\(\s*\d+/\d+\)\s+)?(\S+) (\S+)\s*$"
)


def parse_budget(text: str) -> float:
    budget = tomllib.loads(text)["budget_secs"]
    if isinstance(budget, bool) or not isinstance(budget, (int, float)) or budget <= 0:
        raise ValueError(f"budget_secs must be a positive number, not {budget!r}")
    return float(budget)


def parse_slow_set(text: str) -> tuple[list[str], list[str]]:
    """(tests listed by name, whole modules) from the fast profile's default-filter."""
    expr = tomllib.loads(text)["profile"]["fast"]["default-filter"]
    return _EXACT.findall(expr), _MODULE.findall(expr)


def parse_medians(text: str) -> dict[str, float]:
    """{test: median seconds} from the comment table above `[profile.fast]`."""
    out: dict[str, float] = {}
    for line in text.splitlines():
        if line.strip() == "[profile.fast]":
            break
        m = _MEDIAN.match(line)
        if m:
            out[m.group(2)] = float(m.group(1))
    return out


def durations(output: str) -> dict[str, float]:
    """{`binary-id test path`: seconds} of each test that passed, the longest run of each."""
    out: dict[str, float] = {}
    for line in output.splitlines():
        m = _DONE.match(_ANSI.sub("", line))
        if m:
            key = f"{m.group(2)} {m.group(3)}"
            out[key] = max(out.get(key, 0.0), float(m.group(1)))
    return out


def over_budget(times: dict[str, float], budget: float) -> list[tuple[str, float]]:
    """The tests strictly over the budget, slowest first."""
    return sorted(((k, v) for k, v in times.items() if v > budget), key=lambda kv: (-kv[1], kv[0]))


def report(slow: list[tuple[str, float]], budget: float, limit: int = 20) -> list[str]:
    if not slow:
        return []
    lines = [f"test tiers: {len(slow)} fast-tier test(s) ran over the {budget:g} s budget "
             "(report only; the slow set is .config/nextest.toml):"]
    lines += [f"  {seconds:7.1f} s  {name}" for name, seconds in slow[:limit]]
    if len(slow) > limit:
        lines.append(f"  and {len(slow) - limit} more")
    return lines


def main(argv: list[str]) -> int:
    if len(argv) != 2 or argv[0] != "over-budget":
        print("usage: test_tiers.py over-budget <captured nextest output>", file=sys.stderr)
        return 2
    budget = parse_budget(TIERS_TOML.read_text(encoding="utf-8"))
    output = Path(argv[1]).read_text(encoding="utf-8", errors="replace")
    for line in report(over_budget(durations(output), budget), budget):
        print(line)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
