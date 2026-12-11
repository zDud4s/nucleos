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
RAW_OPEN = re.compile(r'b?r(#*)"')


def rust_char_len(line, i):
    """Length of a char literal starting at the `'` at `i`, or 0 when it is a lifetime."""
    if line.startswith("\\", i + 1):
        end = line.find("'", i + 3, i + 12)
        return 0 if end < 0 else end + 1 - i
    return 3 if line.startswith("'", i + 2) else 0


def comment_segments(line, state, rust):
    """`(comment text pieces, state)` for one source line.

    `state` carries what spans lines: None, "block" (`/* */`), "dq" (a Rust string), "tpl" (a Go raw
    or TS template string) or ("raw", hashes) (a Rust raw string). String bodies are skipped.
    """
    pieces = []
    i = 0
    n = len(line)
    quote = None  # a single-line string opened on this line
    while i < n:
        if state == "block":
            end = line.find("*/", i)
            pieces.append(line[i:] if end < 0 else line[i:end])
            if end < 0:
                return pieces, state
            state = None
            i = end + 2
            continue
        if state is not None:
            if isinstance(state, tuple):
                end = line.find('"' + "#" * state[1], i)
                if end < 0:
                    return pieces, state
                i = end + 1 + state[1]
                state = None
                continue
            close = '"' if state == "dq" else "`"
            while i < n and line[i] != close:
                i += 2 if line[i] == "\\" else 1
            if i >= n:
                return pieces, state
            state = None
            i += 1
            continue
        ch = line[i]
        if quote:
            if ch == "\\":
                i += 2
                continue
            if ch == quote:
                quote = None
        elif rust and ch in "rb" and (i == 0 or not (line[i - 1].isalnum() or line[i - 1] == "_")):
            m = RAW_OPEN.match(line, i)
            if m:
                state = ("raw", len(m.group(1)))
                i = m.end()
                continue
        elif ch == '"':
            if rust:
                state = "dq"
            else:
                quote = ch
        elif ch == "'":
            if rust:
                i += max(rust_char_len(line, i), 1)
                continue
            quote = ch
        elif ch == "`" and not rust:
            state = "tpl"
        elif line.startswith("//", i):
            pieces.append(line[i + 2 :])
            return pieces, state
        elif line.startswith("/*", i):
            state = "block"
            i += 2
            continue
        i += 1
    return pieces, state


def count_text(text, suffix):
    rust = suffix == ".rs"
    count = 0
    state = None
    for line in text.split("\n"):
        pieces, state = comment_segments(line.rstrip("\r"), state, rust)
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
