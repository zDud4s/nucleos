#!/usr/bin/env python3
"""Move a repo's retired `.ai/` agent material into `<state_dir>` and archive the rest.

Spec 2026-11-09-migracao-ai-para-state-dir-design, D1, D4 and section 4 (which overrides D4 for
`memory.md` and `decisions.md`):

* `specs|plans|notes|spikes|handoffs/**` move to `<state_dir>/<same rel>`; an identical copy
  already there is archived as a duplicate, a different one is a collision.
* `memory-archive.md` and `memory-retractions.jsonl` at the `.ai` root follow the same rule
  against `<state_dir>/<name>`, except that a different copy is archived with its diff printed.
* `memory.md` and `decisions.md` are evaluated first: the entries still valid and absent from
  the `<state_dir>` copy are appended to it, then the `.ai` file is archived whole.
* Everything else is archived under `<archive>/<same rel>`.
* A symlink or junction is refused, never followed. An existing archive destination is a
  collision. Any collision or refusal: everything is reported and nothing changes.

An entry is "still valid" only when NONE of these holds (the first that holds is its reason):

1. It is not in the file's format (memory: `- YYYY-MM-DD [topic] fact`; decision: a
   `- Date: YYYY-MM-DD` block with a `- Decision:` field).
2. It is already in `<state_dir>` (memory: same topic and fact; decision: same `- Decision:`
   text), whitespace aside, or appeared earlier in the `.ai` file.
3. Memory only: its exact line is in a `memory-retractions.jsonl` (`.ai` or `<state_dir>`).
4. Memory only: it is in a `memory-archive*.md` (`.ai` or `<state_dir>`), so it was superseded.
5. It declares itself dead: a decision with a `- Superseded:` field, or a memory line or
   `- Decision:` text saying superseded, retracted, obsolete, obsoleto/a or substituído/a por.
6. It mentions the retired `.ai` layout anywhere.
7. Memory only: its topic is outside the closed list of the `<state_dir>` memory.md, if it has one.

The rule errs towards archiving: nothing is lost, and every entry is listed with its reason so the
owner can carry one over by hand. It cannot see a decision that was superseded only in the
daemon's database.

Dry-run is the default and prints the same list `--apply` acts on. `--apply` never deletes a file
and never rewrites an existing entry (entries are only appended); it removes the directories under
`.ai` that the moves left empty and saves the list in the archive. The owner runs it by hand with
the daemon stopped (the daemon scans specs and reads memory).

Run:  python scripts/migrate-ai-layout.py [--repo PATH] [--state-dir PATH] [--archive PATH] [--apply]
"""

import argparse
import difflib
import json
import os
import re
import shutil
import stat
import sys

WARNING = "stop the daemon before --apply (it scans specs and reads memory)"
DRY_RUN_LAST = "dry run: nothing changed; re-run with --apply"
ARCHIVE_NAME = "ai-layout-2026-11-09"
DEFAULT_DEV_HOME = "C:\\nucleos-dev"

MOVED_DIRS = ("specs", "plans", "notes", "spikes", "handoffs")
ROOT_LOGS = ("memory-archive.md", "memory-retractions.jsonl")
CONTEXT_FILES = ("memory.md", "decisions.md")
REPORT_NAME = "carry-over-report"

# The headers the daemon seeds (`core/src/central/context/view.rs`), for a missing state file.
SEEDS = {
    "memory.md": "# Project Memory\n\nOperational facts for future tasks. Format: "
    "`- YYYY-MM-DD [topic] fact`, one line, dated, single topic tag.\n\n## Entries\n",
    "decisions.md": "# Architecture Decisions\n\nTemplate:\n- Date:\n- Decision:\n- Why:\n"
    "- Consequence:\n- Revisit conditions:\n",
}

MEMORY_LINE = re.compile(r"^- (\d{4}-\d{2}-\d{2}) \[([^\[\]]+)\]\s*(\S.*)$")
DECISION_START = re.compile(r"^- Date:\s*\S")
DECISION_DATE = re.compile(r"^- Date:\s*\d{4}-\d{2}-\d{2}")
DECISION_FIELD = re.compile(r"^- (Date|Decision|Why|Consequence|Revisit conditions|Superseded):")
DEAD_WORDS = re.compile(
    r"\b(superseded|retracted|obsolete|obsolet[oa]|substitu[ií]d[oa] por)\b", re.IGNORECASE
)
# `.ai` as a path of its own; `claude.ai` and `.aiff` do not match.
RETIRED_LAYOUT = re.compile(r"(?<![\w-])\.ai(?![\w-])", re.IGNORECASE)
VOCABULARY = re.compile(r"Canonical[^\n]*\n\s*```\n(.*?)```", re.DOTALL)


class Action:
    """One planned step. `verb` is `move`, `archive` or `refuse`."""

    def __init__(self, verb, src, dst, note=None, diff=None):
        self.verb = verb
        self.src = src
        self.dst = dst
        self.note = note
        self.diff = diff or []

    def line(self):
        text = f"{self.verb} {self.src} -> {self.dst}"
        return f"{text} ({self.note})" if self.note else text


def _is_link(path):
    if os.path.islink(path):
        return True
    isjunction = getattr(os.path, "isjunction", None)
    if isjunction is not None:
        return bool(isjunction(path))
    # os.path.isjunction is Python 3.12+; before it, a Windows junction is a reparse point that
    # islink does not report.
    try:
        attrs = getattr(os.lstat(path), "st_file_attributes", 0)
    except OSError:
        return False
    return bool(attrs & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x400))


def _norm(path):
    return os.path.normcase(os.path.realpath(os.path.abspath(path)))


def _inside(child, parent):
    """True when `child` is `parent` or lies under it (normalized, links resolved)."""
    child, parent = _norm(child), _norm(parent)
    try:
        return os.path.commonpath([child, parent]) == parent
    except ValueError:  # different drives
        return False


def _same_bytes(a, b):
    with open(a, "rb") as fa, open(b, "rb") as fb:
        return fa.read() == fb.read()


def _read_text_lines(path):
    with open(path, "r", encoding="utf-8", errors="replace", newline="") as fh:
        return fh.read().splitlines()


def _diff(state_copy, ai_copy):
    """Unified diff from the `<state_dir>` copy to the `.ai` copy, as output lines."""
    return list(
        difflib.unified_diff(
            _read_text_lines(state_copy),
            _read_text_lines(ai_copy),
            fromfile=state_copy,
            tofile=ai_copy,
            lineterm="",
        )
    )


def _join(base, rel):
    return os.path.join(base, *rel.split("/"))


def _classify(src, rel, state_dir, archive):
    """The action for one regular file at `.ai/<rel>`."""
    archive_dst = _join(archive, rel)

    def to_archive(note=None, diff=None):
        if os.path.lexists(archive_dst):
            return Action("refuse", src, archive_dst, "collision: archive destination exists")
        return Action("archive", src, archive_dst, note, diff)

    top = rel.split("/", 1)[0]
    if "/" in rel and top in MOVED_DIRS or rel in ROOT_LOGS:
        state_dst = _join(state_dir, rel)
        if not os.path.lexists(state_dst):
            return Action("move", src, state_dst)
        if os.path.isfile(state_dst) and not _is_link(state_dst) and _same_bytes(src, state_dst):
            return to_archive("duplicate of the <state_dir> copy")
        if rel in ROOT_LOGS and os.path.isfile(state_dst) and not _is_link(state_dst):
            return to_archive("differs from the <state_dir> copy", _diff(state_dst, src))
        return Action("refuse", src, state_dst, "collision: different <state_dir> copy exists")

    return to_archive()


def build_plan(repo, state_dir, archive):
    """Classify every entry under `<repo>/.ai`. Pure: reads only, changes nothing."""
    ai = os.path.join(repo, ".ai")
    plan = []
    for dirpath, dirnames, filenames in os.walk(ai):
        dirnames.sort()
        kept = []
        for name in dirnames:
            full = os.path.join(dirpath, name)
            if _is_link(full):
                rel = os.path.relpath(full, ai).replace(os.sep, "/")
                plan.append(Action("refuse", full, _join(archive, rel), "symlink or junction"))
            else:
                kept.append(name)
        dirnames[:] = kept
        for name in sorted(filenames):
            full = os.path.join(dirpath, name)
            rel = os.path.relpath(full, ai).replace(os.sep, "/")
            if _is_link(full) or not os.path.isfile(full):
                plan.append(Action("refuse", full, _join(archive, rel), "symlink or not a file"))
                continue
            plan.append(_classify(full, rel, state_dir, archive))
    return plan


# --- memory.md and decisions.md ----------------------------------------------


def _squash(text):
    return " ".join(text.split())


def _read_utf8(path):
    """The text of `path` with its newlines untouched, or None when there is no such file."""
    if not os.path.isfile(path):
        return None
    with open(path, "r", encoding="utf-8", newline="") as fh:
        return fh.read()


def _memory_entries(text):
    """The entry lines of a memory.md: after `## Entries`, else from the first `- ` line."""
    lines = [line.rstrip() for line in text.lstrip("\ufeff").splitlines()]
    marker = next((i for i, line in enumerate(lines) if line.strip() == "## Entries"), None)
    if marker is not None:
        start = marker + 1
    else:
        start = next((i for i, line in enumerate(lines) if line.startswith("- ")), len(lines))
    return [line for line in lines[start:] if line.strip() and not line.startswith("#")]


def _decision_blocks(text):
    """`(blocks, stray)`: each `- Date:` block, and the lines of `## ` sections that have none.

    A block ends at the next `- Date:` line or `## ` heading; the text above the first one is the
    header.
    """
    blocks, stray = [], []
    current, in_section = None, False
    for line in text.lstrip("\ufeff").splitlines():
        line = line.rstrip()
        if DECISION_START.match(line):
            current, in_section = [line], False
            blocks.append(current)
        elif line.startswith("## "):
            current, in_section = None, True
        elif current is not None:
            current.append(line)
        elif in_section and line:
            stray.append(line)
    return ["\n".join(block).rstrip() for block in blocks], stray


def _decision_text(block):
    """The value of a block's `- Decision:` field, wrapped lines joined; '' without one."""
    value, inside = [], False
    for line in block.splitlines():
        field = DECISION_FIELD.match(line)
        if field:
            inside = field.group(1) == "Decision"
            if inside:
                value.append(line[field.end() :])
        elif inside:
            value.append(line)
    return _squash(" ".join(value))


def _memory_key(line):
    match = MEMORY_LINE.match(line)
    return (match.group(2).strip(), _squash(match.group(3))) if match else None


def _retired_lines(ai, state_dir):
    """`(retracted, superseded)`: squashed memory lines mapped to why, from both directories."""
    retracted, superseded = {}, set()
    for base in (ai, state_dir):
        if not os.path.isdir(base):
            continue
        for name in sorted(os.listdir(base)):
            path = os.path.join(base, name)
            if not os.path.isfile(path) or _is_link(path):
                continue
            if name.startswith("memory-archive") and name.endswith(".md"):
                superseded.update(
                    _squash(line) for line in _read_text_lines(path) if line.startswith("- ")
                )
            elif name == "memory-retractions.jsonl":
                for raw in _read_text_lines(path):
                    try:
                        record = json.loads(raw)
                        retracted[_squash(record["line"])] = str(record.get("reason", ""))
                    except (ValueError, KeyError, TypeError, AttributeError):
                        continue  # comment, blank or malformed record
    return retracted, superseded


def _judge_memory(ai_text, state_text, ai, state_dir):
    """`[(entry, reason)]` for every `.ai` memory line; reason None means carry it."""
    retracted, superseded = _retired_lines(ai, state_dir)
    known = {_memory_key(line.rstrip()) for line in state_text.splitlines()}
    vocabulary = VOCABULARY.search(state_text.replace("\r\n", "\n"))
    topics = set(vocabulary.group(1).split()) if vocabulary else None
    seen, verdicts = set(), []
    for line in _memory_entries(ai_text):
        key = _memory_key(line)
        flat = _squash(line)
        if key is None:
            reason = "not in the `- YYYY-MM-DD [topic] fact` format"
        elif key in known:
            reason = "already in <state_dir>"
        elif key in seen:
            reason = "repeated in the .ai file"
        elif flat in retracted:
            reason = f"retracted: {retracted[flat]}"
        elif flat in superseded:
            reason = "superseded: listed in a memory-archive"
        elif DEAD_WORDS.search(line):
            reason = "says it is superseded, retracted or obsolete"
        elif RETIRED_LAYOUT.search(line):
            reason = "describes the retired .ai layout"
        elif topics is not None and key[0] not in topics:
            reason = f"topic [{key[0]}] is outside the closed list"
        else:
            reason = None
        if key is not None:
            seen.add(key)
        verdicts.append((line, reason))
    return verdicts


def _judge_decisions(ai_text, state_text):
    """`[(block, reason)]` for every `.ai` decision; reason None means carry it."""
    known = {_decision_text(block) for block in _decision_blocks(state_text)[0]}
    blocks, stray = _decision_blocks(ai_text)
    seen, verdicts = set(), []
    for block in blocks:
        decision = _decision_text(block)
        if not DECISION_DATE.match(block) or not decision:
            reason = "not a dated block with a `- Decision:` field"
        elif decision in known:
            reason = "already in <state_dir>"
        elif decision in seen:
            reason = "repeated in the .ai file"
        elif any(line.startswith("- Superseded:") for line in block.splitlines()):
            reason = "has a `- Superseded:` field"
        elif DEAD_WORDS.search(decision):
            reason = "says it is superseded, retracted or obsolete"
        elif RETIRED_LAYOUT.search(block):
            reason = "describes the retired .ai layout"
        else:
            reason = None
        seen.add(decision)
        verdicts.append((block, reason))
    if stray:
        verdicts.append((stray[0], f"{len(stray)} line(s) in sections with no `- Date:` block"))
    return verdicts


def evaluate(ai, state_dir):
    """What each of `.ai`'s context files would give `<state_dir>`. Reads only.

    Returns `(results, refusals)`, `results` being `[(name, verdicts)]`.
    """
    results, refusals = [], []
    for name in CONTEXT_FILES:
        src = os.path.join(ai, name)
        dst = os.path.join(state_dir, name)
        if not os.path.isfile(src) or _is_link(src):
            continue  # absent, or already refused by the plan
        if os.path.lexists(dst) and (_is_link(dst) or not os.path.isfile(dst)):
            refusals.append(Action("refuse", src, dst, "<state_dir> copy is not a regular file"))
            continue
        try:
            ai_text = _read_utf8(src)
            state_text = _read_utf8(dst) or ""
            if name == "memory.md":
                verdicts = _judge_memory(ai_text, state_text, ai, state_dir)
            else:
                verdicts = _judge_decisions(ai_text, state_text)
        except UnicodeDecodeError:
            refusals.append(Action("refuse", src, dst, "not valid UTF-8"))
            continue
        results.append((name, verdicts))
    return results, refusals


def report_lines(results):
    """The owner's short list: one line per entry, carried or not and why."""
    lines = []
    for name, verdicts in results:
        carried = sum(1 for _entry, reason in verdicts if reason is None)
        lines.append(f"{name}: {carried} carried over, {len(verdicts) - carried} not carried")
        for entry, reason in verdicts:
            if name == "decisions.md" and entry.startswith("- Date:"):
                date = entry.splitlines()[0][len("- Date:") :].strip()
                entry = f"{date} {_decision_text(entry)}"
            short = entry if len(entry) <= 110 else entry[:107] + "..."
            if reason is None:
                lines.append(f"  carry: {short}")
            else:
                lines.append(f"  not carried [{reason}]: {short}")
    return lines


def append_entries(state_dir, results):
    """Append the carried entries to the `<state_dir>` files; existing bytes stay as they are."""
    for name, verdicts in results:
        carried = [entry for entry, reason in verdicts if reason is None]
        if not carried:
            continue
        path = os.path.join(state_dir, name)
        old = _read_utf8(path)
        if old is None:
            old = SEEDS[name]
        newline = "\r\n" if "\r\n" in old else "\n"
        if not old.endswith("\n"):
            old += newline
        if name == "decisions.md":
            added = "".join(newline + block.replace("\n", newline) + newline for block in carried)
        else:
            if old.rstrip().endswith("## Entries"):
                old += newline
            added = "".join(line + newline for line in carried)
        os.makedirs(state_dir, exist_ok=True)
        temp = f"{path}.{os.getpid()}.tmp"
        with open(temp, "x", encoding="utf-8", newline="") as fh:
            fh.write(old + added)
        os.replace(temp, path)


def save_report(archive, lines):
    """Keep the list beside the archived files, under a name that is still free."""
    os.makedirs(archive, exist_ok=True)
    number = 0
    while True:
        suffix = f".{number}" if number else ""
        path = os.path.join(archive, f"{REPORT_NAME}{suffix}.txt")
        try:
            with open(path, "x", encoding="utf-8") as fh:
                fh.write("\n".join(lines) + "\n")
            return path
        except FileExistsError:
            number += 1


# --- applying ----------------------------------------------------------------


class PartialApply(Exception):
    """A move/archive failed mid-apply; carries what went and what is left."""

    def __init__(self, error, moved, remaining):
        super().__init__(str(error))
        self.error = error
        self.moved = moved
        self.remaining = remaining


def apply(plan, ai):
    """Perform every move/archive, then prune the emptied directories under `ai`.

    Returns the paths still left under `ai` (empty when everything went). Stops at the first
    failed step and raises `PartialApply`; nothing already moved is rolled back.
    """
    for action in plan:
        if action.verb == "refuse":
            raise ValueError(f"refusing to apply a plan with a refusal: {action.line()}")
    moved = []
    for index, action in enumerate(plan):
        try:
            if os.path.lexists(action.dst):
                raise FileExistsError(f"destination appeared since planning: {action.dst}")
            os.makedirs(os.path.dirname(action.dst), exist_ok=True)
            shutil.move(action.src, action.dst)
        except OSError as exc:
            raise PartialApply(exc, moved, plan[index:]) from None
        moved.append(action)
    for dirpath, _dirnames, _filenames in os.walk(ai, topdown=False):
        try:
            os.rmdir(dirpath)
        except OSError:
            pass
    left = []
    if os.path.lexists(ai):
        for dirpath, dirnames, filenames in os.walk(ai):
            left.extend(os.path.join(dirpath, n) for n in dirnames + filenames)
        if not left:
            left.append(ai)
    return left


def _state_dir_from_project(repo):
    path = os.path.join(repo, ".nucleos", "workflow", "project.json")
    try:
        with open(path, "r", encoding="utf-8") as fh:
            data = json.load(fh)
    except (OSError, ValueError):
        return None
    value = data.get("state_dir") if isinstance(data, dict) else None
    return value if isinstance(value, str) and value else None


def _default_archive():
    dev_home = os.environ.get("NUCLEOS_DEV_HOME") or DEFAULT_DEV_HOME
    return os.path.join(dev_home, "archive", ARCHIVE_NAME)


def main(argv):
    # Entries are free text; a console that cannot encode a character must not stop the run.
    if hasattr(sys.stdout, "reconfigure"):
        sys.stdout.reconfigure(errors="replace")
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    default_repo = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
    parser.add_argument("--repo", default=default_repo)
    parser.add_argument("--state-dir", dest="state_dir")
    parser.add_argument("--archive")
    parser.add_argument("--apply", action="store_true")
    args = parser.parse_args(argv)

    print(WARNING)
    repo = os.path.abspath(args.repo)
    state_dir = args.state_dir or _state_dir_from_project(repo)
    if not state_dir:
        print(
            "no state_dir: .nucleos/workflow/project.json is missing or unreadable; pass --state-dir"
        )
        return 2
    state_dir = os.path.abspath(state_dir)
    archive = os.path.abspath(args.archive) if args.archive else _default_archive()

    ai = os.path.join(repo, ".ai")
    # A linked `.ai` is refused outright: walking it would move the link target's files.
    if os.path.lexists(ai) and _is_link(ai):
        print(f"refuse {ai}: .ai is a symlink or junction; nothing changed")
        return 1
    if not os.path.isdir(ai):
        print("nothing to migrate")
        return 0

    # The archive or state dir inside `.ai` (or `.ai` inside either) would make the moves
    # feed the walk or empty the destination.
    for label, other in (("archive", archive), ("state_dir", state_dir)):
        if _inside(other, ai) or _inside(ai, other):
            print(f"refuse: {label} {other} and {ai} are inside one another; nothing changed")
            return 1

    plan = build_plan(repo, state_dir, archive)
    results, refusals = evaluate(ai, state_dir)
    shown = plan + refusals
    counts = {"move": 0, "archive": 0, "refuse": 0}
    for action in shown:
        counts[action.verb] += 1
        print(action.line())
        for line in action.diff:
            print(line)
    report = report_lines(results)
    for line in report:
        print(line)
    print(f"{counts['move']} move, {counts['archive']} archive, {counts['refuse']} refuse")

    if counts["refuse"]:
        print("refusals or collisions found: nothing changed")
        return 1
    if not args.apply:
        print(DRY_RUN_LAST)
        return 0

    # Entries and their list go first: after a partial move, a re-run finds them already there.
    try:
        if results:
            print(f"carry-over list saved to {save_report(archive, report)}")
            append_entries(state_dir, results)
    except OSError as exc:
        print(f"apply stopped before any move: {exc}")
        return 1

    try:
        left = apply(plan, ai)
    except PartialApply as failure:
        print(f"apply stopped: {failure.error}")
        print(f"moved ({len(failure.moved)}):")
        for action in failure.moved:
            print(f"  {action.src} -> {action.dst}")
        print(f"left under .ai ({len(failure.remaining)}):")
        for action in failure.remaining:
            print(f"  {action.src}")
        print("close the program holding the file and re-run (dry-run first)")
        return 1
    if left:
        print("left under .ai after apply:")
        for path in left:
            print(f"  {path}")
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
