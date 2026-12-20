#!/usr/bin/env python3
"""Git merge driver for the attribute `merge=union`: the union merge, then the module map fix.

`.gitattributes` marks core/MODULE_MAP.md and the generated route index `merge=union`. Git prefers
a configured driver of that name over its built-in one, so `scripts/install-hooks.sh` sets
`merge.union.driver` to run this (with `%O`, the ancestor). For core/MODULE_MAP.md the rows are
merged three-way keyed by path against the ancestor (see `settle_row`), then deduped, sorted and
stripped of spec references (scripts/fix_module_map.py); lines outside the row block keep the union
result, and every other path keeps the plain union. Where nothing is configured git's built-in
union runs, so this is only ever an improvement.

Usage (as git calls it):  merge_module_map.py <ancestor> <ours> <theirs> <path>
The merged text replaces <ours>; exit 0 means merged.
"""

import importlib.util
import subprocess
import sys
from pathlib import Path

MAP_PATH = "core/MODULE_MAP.md"


def load_fix_module():
    here = Path(__file__).resolve().parent
    spec = importlib.util.spec_from_file_location("fix_module_map", here / "fix_module_map.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


def map_rows(ci, text):
    """`{path: row}` of the rows in the module map block of `text`, or None without a block."""
    lines = ci.normalize_map(text).split("\n")
    block = ci.map_block(lines)
    if block is None:
        return None
    return {ci.row_key(line): line.rstrip("\r") for line in lines[block[0] : block[1]] if line.startswith("| `")}


def fits(ci, row):
    return len(ci.row_cell(row)) <= ci.MODULE_MAP_CELL_MAX_CHARS


def settle_row(ci, base, ours, theirs):
    """The merged row for one path (None: no row), from its base, ours and theirs rows.

    A side that left the row as the base had it yields to the other; two different changes take
    theirs, the incoming side (in a daemon "merge master into branch" that is master), and a
    change against a deletion keeps the changed row. A chosen row over the cap gives way to
    whichever side's row fits it, so a trimmed row is never overwritten by its long ancestor."""
    if ours == theirs:
        return ours
    if ours == base:
        chosen = theirs
    elif theirs == base:
        chosen = ours
    elif theirs is None:
        chosen = ours
    elif ours is None:
        chosen = theirs
    else:
        chosen = theirs
    if chosen is not None and not fits(ci, chosen):
        alternatives = [row for row in (theirs, ours) if row is not None and fits(ci, row)]
        if alternatives:
            return alternatives[0]
    return chosen


def merge_rows(ci, base_text, ours_text, theirs_text, union_text):
    """`union_text` with its module map row block replaced by the row-level three-way merge of the
    three versions, keyed by path; the union keeps every line outside the row block. None when
    ours, theirs or the union has no row block (the union result stands then)."""
    ours = map_rows(ci, ours_text)
    theirs = map_rows(ci, theirs_text)
    base = map_rows(ci, base_text) or {}
    lines = union_text.split("\n")
    block = ci.map_block(lines)
    if ours is None or theirs is None or block is None:
        return None
    rows = []
    for key in sorted(set(base) | set(ours) | set(theirs)):
        row = settle_row(ci, base.get(key), ours.get(key), theirs.get(key))
        if row is not None:
            rows.append(row)
    return "\n".join(lines[: block[0]] + rows + lines[block[1] :])


def main(argv):
    ancestor, ours, theirs = argv[1:4]
    path = argv[4] if len(argv) > 4 else ""
    texts = [Path(name).read_bytes().decode("utf-8", errors="replace") for name in (ancestor, ours, theirs)]
    merged = subprocess.run(["git", "merge-file", "--union", ours, ancestor, theirs])
    if merged.returncode < 0 or merged.returncode > 127:
        return 1
    if path != MAP_PATH:
        return 0
    module = load_fix_module()
    target = Path(ours)
    text = target.read_bytes().decode("utf-8")
    text = merge_rows(module.ci, *texts, text) or text
    target.write_bytes(module.fix(text).encode("utf-8"))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
