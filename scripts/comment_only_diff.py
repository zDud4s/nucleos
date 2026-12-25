#!/usr/bin/env python3
"""Check that a branch changes comments and blank lines only.

Usage: python scripts/comment_only_diff.py [<base-ref>] [--worktree]

Diffs `<base>...HEAD` (or `<base>` against the working tree with --worktree) for source files and
exits 1, printing `file:line: <line>`, when a changed line is code. A changed line is fine when it is
blank or a pure comment line, or when it is code that reappears unchanged (modulo a trailing `//` or
`#` comment) on the other side of the same hunk. Added, deleted and renamed source files fail.
When unsure (unterminated string, raw string, template literal) only an identical line passes.
"""

import re
import subprocess
import sys

EXTENSIONS = (".rs", ".go", ".ts", ".tsx", ".js", ".mjs", ".py")
HUNK = re.compile(r"^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@")


def is_comment_line(stripped, py):
    """True for a blank line or a line that is only comment text."""
    if not stripped:
        return True
    if py:
        return stripped.startswith("#")
    if stripped.startswith("//"):
        return True
    if stripped.startswith("/*"):
        end = stripped.find("*/", 2)
        return end < 0 or not stripped[end + 2 :].strip()
    if stripped == "*" or stripped.startswith("* "):
        return True
    return stripped.startswith("*/") and not stripped[2:].strip()


def strip_trailing_comment(line, ext):
    """The code part of `line` without a trailing comment, or None when it cannot be told safely."""
    py = ext == ".py"
    single_quotes = py or ext in (".ts", ".tsx", ".js", ".mjs")
    quote = None
    i = 0
    n = len(line)
    while i < n:
        ch = line[i]
        if quote:
            if ch == "\\":
                i += 2
                continue
            if ch == quote:
                quote = None
        elif ch == '"':
            if i > 0 and line[i - 1] in "rb#" and not py:
                return None  # possible raw string
            quote = ch
        elif ch == "`":
            return None  # template or raw string, may span lines
        elif ch == "'":
            if single_quotes:
                quote = ch
            elif line.startswith("\\", i + 1):
                end = line.find("'", i + 3)
                if end < 0:
                    return None
                i = end + 1
                continue
            elif line.startswith("'", i + 2):
                i += 3
                continue
            # otherwise a Rust lifetime: plain code
        elif py and ch == "#":
            return line[:i].rstrip()
        elif not py and line.startswith("//", i):
            return line[:i].rstrip()
        elif not py and line.startswith("/*", i):
            return None
        i += 1
    if quote:
        return None
    return line.rstrip()


def parse_diff(text):
    """Yield `(path, hunk)` with hunk = list of (sign, lineno, text)."""
    path = None
    hunk = None
    old = new = 0
    for raw in text.split("\n"):
        if raw.startswith("+++ "):
            path = raw[4:]
            path = path[2:] if path.startswith("b/") else path
            continue
        if raw.startswith("--- ") or raw.startswith("diff "):
            if raw.startswith("diff "):
                hunk = None
            continue
        m = HUNK.match(raw)
        if m:
            if hunk is not None:
                yield path, hunk
            hunk = []
            old, new = int(m.group(1)), int(m.group(3))
            continue
        if hunk is None:
            continue
        if raw.startswith("-"):
            hunk.append(("-", old, raw[1:].rstrip("\r")))
            old += 1
        elif raw.startswith("+"):
            hunk.append(("+", new, raw[1:].rstrip("\r")))
            new += 1
    if hunk is not None:
        yield path, hunk


def offending(path, hunk):
    """Lines of one hunk that are code changes, as (sign, lineno, text)."""
    ext = "." + path.rsplit(".", 1)[-1]
    side = {"-": [], "+": []}
    for sign, no, text in hunk:
        if not is_comment_line(text.strip(), ext == ".py"):
            code = strip_trailing_comment(text.strip(), ext)
            # Unsure: only an identical line on the other side counts as unchanged.
            side[sign].append((no, text, text.strip() if code is None else code))
    bad = []
    pool = {s: [x[2] for x in side[s]] for s in "-+"}
    for sign, other in (("-", "+"), ("+", "-")):
        remaining = list(pool[other])
        for no, text, code in side[sign]:
            if code in remaining:
                remaining.remove(code)
            else:
                bad.append((sign, no, text))
    return sorted(bad, key=lambda b: (b[0] != "-", b[1]))


def git(*args):
    out = subprocess.run(["git", *args], capture_output=True, text=True, encoding="utf-8", errors="replace")
    if out.returncode != 0:
        sys.stderr.write(out.stderr)
        sys.exit(2)
    return out.stdout


def integration_branch():
    """The branch `git config nucleos.integrationBranch` names, else master."""
    out = subprocess.run(["git", "config", "--get", "nucleos.integrationBranch"],
                         capture_output=True, text=True, encoding="utf-8", errors="replace")
    return out.stdout.strip() or "master"


def check(base, worktree=False):
    """Return the list of problem strings for the diff against `base`."""
    rng = [base] if worktree else [f"{base}...HEAD"]
    problems = []
    for entry in git("diff", "--name-status", "-M", *rng).splitlines():
        parts = entry.split("\t")
        if parts[0][0] in "ADRC" and any(p.endswith(EXTENSIONS) for p in parts[1:]):
            problems.append(f"{' -> '.join(parts[1:])}: file {parts[0]} (added, deleted or renamed)")
    patterns = [f"*{e}" for e in EXTENSIONS]
    text = git("diff", "-U0", "--no-color", "--no-ext-diff", "--no-renames", *rng, "--", *patterns)
    for path, hunk in parse_diff(text):
        if not path.endswith(EXTENSIONS):
            continue
        for sign, no, line in offending(path, hunk):
            problems.append(f"{path}:{no}: {sign}{line}")
    return problems


def main(argv):
    args = [a for a in argv if not a.startswith("--")]
    problems = check(args[0] if args else integration_branch(), "--worktree" in argv)
    for p in problems:
        print(p)
    return 1 if problems else 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
