#!/usr/bin/env python3
"""Ratchet on history-style comments in `core/`, `sidecars/`, `shell/src` and `shell/src-tauri/src`.

A comment that narrates the past ("used to", "no longer", a date, a spec step `S12`) goes stale the
moment the code moves on. Each file's count of such comment lines is pinned in
`scripts/comment-history-baseline.json`; a count may shrink but never grow, and a file that is not in
the baseline must have none. A line is exempt when it carries `history-ok`, or when the phrase sits
inside a double-quoted segment (a verbatim quote of a spec).

Run from the repo root:
  python scripts/comment_history.py            check against the baseline (exit 1 on a problem)
  python scripts/comment_history.py --update   rewrite the baseline from the tree (explicit only)
"""

import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
BASELINE = "scripts/comment-history-baseline.json"
SCAN_DIRS = ("core", "sidecars", "shell/src", "shell/src-tauri/src")
EXTENSIONS = {".rs", ".go", ".ts", ".tsx"}
SKIP_DIRS = {"node_modules", "target", "dist", "dist-remote"}
EXEMPT = "history-ok"
# `used to` only as past narrative ("is used to compute" is not); `S12` only where it reads as a spec
# step (S1-S99 before `:`/`-`/`)` or at the end of the comment, or after `spec`/`step`), not S3 or S256.
HISTORY = re.compile(
    r"\b20\d\d-\d\d-\d\d\b|\bno longer\b"
    r"|\b(?i:it|this|we|that) used to\b|\bused to (?:be|have|do|work|return|live|run)\b"
    r"|\b(?:spec|step) S\d{1,2}\b|\bS\d{1,2}\b(?=\s*(?:[:)\-–]|$))"
)
QUOTED = re.compile(r'"[^"\n]*"')


def comment_segments(line, in_block, quotes):
    """`(comment text pieces, still inside a block comment)` for one source line."""
    pieces = []
    i = 0
    quote = None
    while i < len(line):
        if in_block:
            end = line.find("*/", i)
            pieces.append(line[i:] if end < 0 else line[i:end])
            if end < 0:
                return pieces, True
            in_block = False
            i = end + 2
            continue
        ch = line[i]
        if quote:
            if ch == "\\":
                i += 2
                continue
            if ch == quote:
                quote = None
        elif ch in quotes:
            quote = ch
        elif line.startswith("//", i):
            pieces.append(line[i + 2 :])
            return pieces, False
        elif line.startswith("/*", i):
            in_block = True
            i += 2
            continue
        i += 1
    return pieces, in_block


def count_text(text, suffix):
    quotes = '"' if suffix == ".rs" else "\"'`"
    count = 0
    in_block = False
    for line in text.split("\n"):
        if not in_block and "/*" not in line and ("//" not in line or not HISTORY.search(line)):
            continue  # cheap pre-filter: no comment can start, or nothing in the line can match
        pieces, in_block = comment_segments(line.rstrip("\r"), in_block, quotes)
        if not pieces or EXEMPT in line:
            continue
        unquoted = QUOTED.sub(" ", " ".join(pieces))
        if HISTORY.search(unquoted):
            count += 1
    return count


def count_file(path):
    path = Path(path)
    if path.suffix not in EXTENSIONS:
        return 0
    return count_text(path.read_text(encoding="utf-8", errors="replace"), path.suffix)


def source_files(directory):
    for entry in sorted(directory.iterdir(), key=lambda p: p.name):
        if entry.is_dir():
            if entry.name in SKIP_DIRS:
                continue
            yield from source_files(entry)
        elif entry.suffix in EXTENSIONS:
            yield entry


def scan(root):
    """`{repo-relative path: count}` for every file with a hit."""
    root = Path(root)
    found = {}
    for name in SCAN_DIRS:
        directory = root / name
        if not directory.is_dir():
            continue
        for path in source_files(directory):
            count = count_file(path)
            if count > 0:
                found[path.relative_to(root).as_posix()] = count
    return found


def check(counts, baseline):
    problems = []
    for path, count in sorted(counts.items()):
        allowed = baseline.get(path, 0)
        if count > allowed:
            where = "is not in the baseline" if path not in baseline else f"grew past its baseline of {allowed}"
            problems.append(
                f"{path}: {count} history-style comments, {where}: reword them as what the code does "
                f"now (or mark a verbatim spec quote or a deliberate history note with `// {EXEMPT}`)"
            )
    return problems


def main(root=ROOT, argv=None):
    argv = sys.argv[1:] if argv is None else argv
    root = Path(root)
    counts = scan(root)
    base_path = root / BASELINE
    if "--update" in argv:
        base_path.parent.mkdir(parents=True, exist_ok=True)
        base_path.write_text(json.dumps(dict(sorted(counts.items())), indent=2) + "\n", encoding="utf-8")
        return 0
    if not base_path.is_file():
        print(f"{BASELINE} is missing: run `python scripts/comment_history.py --update`")
        return 1
    baseline = json.loads(base_path.read_text(encoding="utf-8"))
    problems = check(counts, baseline)
    for problem in problems:
        print(problem)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main())
