"""Which cargo target slot built a unit's base (scripts/heavy.py, try_lease_slot).

A new unit's worktree has never held a slot, so same-worktree affinity says nothing about it and
it landed on an arbitrary one. Each lease now records the commits its worktree built from, and a
unit prefers the slot whose record reaches closest to its own HEAD: the one that last built its
base, whose dependency artifacts are the likeliest to still be fresh.

Fail-open: no git, or a slot record written before this module, just means no match.
"""

from __future__ import annotations

import functools
import subprocess

UNIT_DEPTH = 200  # commits of the unit's history searched for its base
SLOT_DEPTH = 50  # commits kept on a slot record


def _git(worktree: str, *args: str) -> list[str]:
    out = subprocess.run(["git", "-C", worktree, *args], capture_output=True, text=True,
                         timeout=10, check=True)
    return out.stdout.split("\n")


@functools.lru_cache(maxsize=16)  # a queued lease is polled; one broker run asks git once
def of(worktree: str) -> dict | None:
    """`{"repo": <git common dir>, "commits": [HEAD, ...]}`, or None when git cannot say."""
    try:
        repo = _git(worktree, "rev-parse", "--path-format=absolute", "--git-common-dir")[0]
        commits = _git(worktree, "rev-list", f"--max-count={UNIT_DEPTH}", "HEAD")
        return {"repo": repo, "commits": [c for c in commits if c]}
    except (OSError, subprocess.SubprocessError):
        return None


def record(lineage: dict | None) -> dict | None:
    """What a slot record keeps of its owner's lineage."""
    if not lineage:
        return None
    return {"repo": lineage["repo"], "commits": lineage["commits"][:SLOT_DEPTH]}


def distance(lineage: dict | None, rec: dict) -> tuple[int, int] | None:
    """(commits from the unit's HEAD to the newest one the slot also built from, commits the
    slot had moved past it), smaller is closer; None when the histories do not meet. The repo
    must match: separate repositories can hold identical commit ids."""
    theirs = rec.get("lineage")
    if not lineage or not isinstance(theirs, dict) or theirs.get("repo") != lineage["repo"]:
        return None
    past = {sha: i for i, sha in enumerate(theirs.get("commits") or [])}
    return next(((i, past[sha]) for i, sha in enumerate(lineage["commits"]) if sha in past), None)


def ranker(lineage: dict | None, is_own):
    """Sort key over `(k, slot record)`, best first: this worktree's own slot (`is_own` of the
    record's last_worktree), the slot that built closest to the unit's base, a never-used one,
    the least recently used."""
    def rank(item):
        k, rec = item
        acquired = float(rec.get("acquired") or 0)
        if is_own(rec.get("last_worktree")):
            return (0, -acquired, k)
        near = distance(lineage, rec)
        if near is not None:
            return (1, *near, -acquired, k)
        if not rec.get("last_worktree"):
            return (2, 0.0, k)
        return (3, acquired, k)
    return rank
