#!/usr/bin/env python3
"""Rewrite core/MODULE_MAP.md so its rows are one per line, unique, sorted by path and free of spec references,
and every `.rs` file on disk has a row (a moved file's row follows it; a new file gets a TODO row).

Run after a merge that left duplicate or unsorted rows (`core/MODULE_MAP.md merge=union` in
.gitattributes keeps both sides' rows; this settles them):  python scripts/fix_module_map.py
Of two rows for one path the one within the cell cap is kept (the longer when both fit, the shorter
when neither does), so the choice is deterministic; drop the stale one by hand if it was the wrong
pick. A row still over the cell cap is listed on stderr and the exit code is 1: its prose is cut by
hand, never by this script. Specs are private, so a row's description never points at one: the
patterns below mirror site/tests/spec-refs.test.mjs and the matching text is removed.
`fix` is also what scripts/merge_module_map.py applies after a union merge.
"""

import importlib.util
import re
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("check_invariants", HERE / "check_invariants.py")
ci = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ci)

SPEC_PATTERNS = [
    re.compile(r"§"),
    re.compile(r"\b\d{4}-\d{2}-\d{2}-[a-z]|\bspikes?\s+\d{4}"),
    re.compile(r"\bS\d+[a-z]?\b"),
    re.compile(r"docs/specs|state_dir>?/specs|\{specs\b|`specs`"),
    re.compile(r"\bspecs?\s+(section\b|\d|`|[A-Z]\d*\b|[a-z0-9]+(-[a-z0-9]+)+)"),
    re.compile(r"\b[a-z0-9]+(-[a-z0-9]+)+\s+spec\b"),
    re.compile(r"\bspecs?\s*\)|\(\s*specs?\b", re.IGNORECASE),
    re.compile(r"\bSpec [A-Z]\d*\b"),
    re.compile(r"\b(see|the design|the owning|owner's)\s+spec\b", re.IGNORECASE),
]
# A bare decision or step tag ("D4", "F3-3"); matched with code spans blanked, like the site test.
TAG = re.compile(r"\b[A-F]\d{1,2}[a-z]?(-[A-F]?\d{1,2}[a-z]?)?(?![\w%-]|\.\w)|\bR\d{1,2}\b")
CODE_SPAN = re.compile(r"`[^`]*`")


def blank_code(text):
    return CODE_SPAN.sub(lambda m: " " * len(m.group(0)), text)


def first_ref(text):
    """`(start, end)` of the first spec reference in `text`, widened to the end of the word (or
    code span) it began in; None when there is none."""
    found = None
    for pattern in SPEC_PATTERNS:
        m = pattern.search(text)
        if m and (found is None or m.start() < found[0]):
            found = (m.start(), m.end())
    m = TAG.search(blank_code(text))
    if m and (found is None or m.start() < found[0]):
        found = (m.start(), m.end())
    if found is None:
        return None
    start, end = found
    if text[start:end].count("`") % 2:
        close = text.find("`", end)
        end = len(text) if close < 0 else close + 1
    while end < len(text) and text[end] not in " ,;)":
        end += 1
    return start, end


def cut_out(text, start, end):
    """`text` without `text[start:end]`, tidying only the whitespace and the emptied parentheses
    that the removal leaves at that spot."""
    left, right = text[:start], text[end:]
    while left.rstrip(" ").endswith("(") and right.lstrip(" ").startswith(")"):
        left, right = left.rstrip(" ")[:-1], right.lstrip(" ")[1:]
    left = left.rstrip(" ")
    if left.endswith("("):
        right = right.lstrip(" ")
    joined = not right or right[0] in " .,;:)" or left.endswith("(")
    return left + ("" if joined else " ") + right


def strip_spec_refs(row):
    """`row` without spec references: the key cell stays, a parenthesis holding a reference goes
    whole and any other reference goes alone. A row with no reference comes back unchanged."""
    cut = row.find("` |")
    head, text = (row[: cut + 3], row[cut + 3 :]) if cut >= 0 else ("", row)
    for _ in range(200):
        ref = first_ref(text)
        if ref is None:
            break
        start, end = ref
        open_at = text.rfind("(", 0, start + 1)
        close_at = text.find(")", end)
        if open_at >= 0 and close_at >= 0 and ")" not in text[open_at:start] and "(" not in text[end:close_at]:
            start, end = open_at, close_at + 1
        text = cut_out(text, start, end)
    return head + text


def strip_map_refs(text):
    """`text` with every row of the module map block free of spec references."""
    lines = text.split("\n")
    block = ci.map_block(lines)
    if block is None:
        return text
    for index in range(block[0], block[1]):
        if lines[index].startswith("| `"):
            lines[index] = strip_spec_refs(lines[index])
    return "\n".join(lines)


def fix(text):
    """The text with rows joined, deduped, sorted by path and stripped of spec references."""
    return strip_map_refs(ci.normalize_map(text))


PLACEHOLDER = "TODO: say what this file is responsible for."


def files_on_disk(core):
    """Map keys of every `.rs` file the module-map check scans (`check_invariants.source_dirs`)."""
    return {
        prefix + name
        for prefix, directory in ci.source_dirs(Path(core))
        for name, _ in ci.rust_files(directory)
    }


def basename(key):
    return key.rsplit("/", 1)[-1]


def add_missing_rows(text, on_disk):
    """The text with a row for every file in `on_disk` that has none in the map section.

    A file that moved keeps its description: when a row names a file that no longer exists and is
    the only such row with the new file's name (and the new file the only missing one with it),
    that row is re-keyed to the new path. Any other missing file gets a row with PLACEHOLDER, for
    the author to fill. Rows for absent files that are not re-keyed stay: `check_invariants.py`
    keeps reporting them, as a removal is a judgement this script does not make."""
    lines = text.split("\n")
    block = ci.map_block(lines)
    if block is None:
        return text
    mapped = ci.mapped_files(text)
    missing = sorted(set(on_disk) - mapped)
    if not missing:
        return text
    stale = sorted(mapped - set(on_disk))
    moved = {}
    for name in missing:
        olds = [s for s in stale if basename(s) == basename(name)]
        news = [m for m in missing if basename(m) == basename(name)]
        if len(olds) == 1 and len(news) == 1:
            moved[olds[0]] = name
    start, end = block
    for index in range(start, end):
        line = lines[index].rstrip("\r")
        key = ci.row_key(line) if line.startswith("| `") else None
        if key in moved:
            lines[index] = f"| `{moved[key]}` |" + line[3 + len(key) + 3 :]
    added = [f"| `{name}` | {PLACEHOLDER} |" for name in missing if name not in moved.values()]
    return "\n".join(lines[:end] + added + lines[end:])


def over_cap_rows(text):
    """`(path, cell length)` of every row of the map block over the cell cap, in file order."""
    lines = text.split("\n")
    block = ci.map_block(lines)
    if block is None:
        return []
    found = []
    for line in lines[block[0] : block[1]]:
        length = len(ci.row_cell(line))
        if line.startswith("| `") and length > ci.MODULE_MAP_CELL_MAX_CHARS:
            found.append((ci.row_key(line), length))
    return found


def main(root=HERE.parent):
    path = Path(root) / "core" / "MODULE_MAP.md"
    old = path.read_bytes().decode("utf-8")
    new = fix(add_missing_rows(old, files_on_disk(Path(root) / "core")))
    if new == old:
        print("core/MODULE_MAP.md already normalised")
    else:
        path.write_bytes(new.encode("utf-8"))
        print("core/MODULE_MAP.md normalised")
    # Shortening a row is a judgement about its prose, so it is reported, never rewritten.
    long_rows = over_cap_rows(new)
    for key, length in long_rows:
        print(
            f"over the {ci.MODULE_MAP_CELL_MAX_CHARS}-char cell cap: `{key}` has {length} characters; "
            "cut it to one sentence by hand",
            file=sys.stderr,
        )
    return 1 if long_rows else 0


if __name__ == "__main__":
    sys.exit(main())
