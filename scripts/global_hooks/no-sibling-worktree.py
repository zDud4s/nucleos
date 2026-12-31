"""PreToolUse hook: refuse a `git worktree add|move` whose target lies outside the main checkout.

Versioned source: scripts/global_hooks/ in the nucleos repository; installed in ~/.claude/hooks.

Owner decision, 2026-10-19: C:\\Projects holds one folder per project. Sessions kept creating
`../<repo>-<name>` worktrees beside the repository, and the projects dir filled with dozens of
them. A worktree goes inside the repo instead, in `.claude/worktrees/<name>` (gitignored).

Fails open: anything it cannot parse or resolve is allowed. Starts no process: a `git` child on a
stalled machine outlives the hook limit, and a cancelled hook lets the command run.
"""
import json
import os
import re
import shlex
import sys

# The time this guard allows itself inside the hook limit it shares with the dispatcher.
BUDGET_SECONDS = 2

SEGMENT = re.compile(r"\bgit\b(?P<pre>[^;&|\n]*?)\bworktree\s+(?P<verb>add|move)\b(?P<args>[^;&|\n]*)")
CD = re.compile(r"(?:^|[;&|\n]\s*)(?:cd|Set-Location|sl)\s+(\"[^\"]+\"|'[^']+'|\S+)")
VALUED = {"-b", "-B", "--reason", "--orphan"}


def split(text):
    try:
        parts = shlex.split(text, posix=False)
    except ValueError:
        return None
    return [p[1:-1] if len(p) > 1 and p[0] == p[-1] and p[0] in "\"'" else p for p in parts]


def native(path):
    """`/c/Projects` (Git Bash) as `C:/Projects`, on Windows."""
    m = re.match(r"^/([a-zA-Z])(/|$)(.*)", path)
    return f"{m.group(1).upper()}:/{m.group(3)}" if os.name == "nt" and m else path


def positionals(args):
    out, skip = [], False
    for a in args:
        if skip:
            skip = False
        elif a in VALUED:
            skip = True
        elif not a.startswith("-"):
            out.append(a)
    return out


def _is_git_dir(gitdir):
    """The common dir of `gitdir`, or None when it is not a git directory."""
    if not os.path.isfile(os.path.join(gitdir, "HEAD")):
        return None
    common = gitdir
    pointer = os.path.join(gitdir, "commondir")
    if os.path.isfile(pointer):
        with open(pointer, encoding="utf-8") as fh:
            common = os.path.join(gitdir, fh.read().rstrip("\r\n"))
    common = os.path.realpath(common)
    if all(os.path.isdir(os.path.join(common, d)) for d in ("objects", "refs")):
        return common
    return None


def common_dir(base, env):
    """What `git -C base rev-parse --git-common-dir` answers, read from the files."""
    start = os.path.realpath(base)
    if not os.path.isdir(start):
        return None
    if env.get("GIT_DIR"):
        common = _is_git_dir(os.path.join(start, env["GIT_DIR"]))
        if common and env.get("GIT_COMMON_DIR"):
            return os.path.realpath(os.path.join(start, env["GIT_COMMON_DIR"]))
        return common
    ceilings = {os.path.normcase(os.path.realpath(c))
                for c in (env.get("GIT_CEILING_DIRECTORIES") or "").split(os.pathsep) if c}
    here = start
    while True:
        dot = os.path.join(here, ".git")
        if os.path.isfile(dot):
            # A linked worktree or a submodule: `gitdir: <path>`. A broken one is fatal to git.
            with open(dot, encoding="utf-8") as fh:
                text = fh.read().rstrip("\r\n")
            if not text.startswith("gitdir: "):
                return None
            return _is_git_dir(os.path.join(here, text[len("gitdir: "):]))
        common = (os.path.isdir(dot) and _is_git_dir(dot)) or _is_git_dir(here)
        if common:
            return common
        parent = os.path.dirname(here)
        if parent == here or os.path.normcase(parent) in ceilings:
            return None
        here = parent


def main_root(base):
    try:
        common = common_dir(base, os.environ)
    except Exception:
        return None
    # A submodule's common dir is `.git/modules/<name>`, a bare repository's is itself: neither
    # has a main checkout to keep worktrees inside.
    if not common or os.path.basename(common) != ".git":
        return None
    return os.path.normcase(os.path.dirname(common))


def deny(reason):
    print(json.dumps({"hookSpecificOutput": {"hookEventName": "PreToolUse",
                                             "permissionDecision": "deny",
                                             "permissionDecisionReason": reason}}))
    sys.exit(0)


def main():
    try:
        event = json.load(sys.stdin)
    except Exception:
        return
    command = (event.get("tool_input") or {}).get("command") or ""
    # Complete: SEGMENT needs both words literally, so nothing it matches is skipped.
    if "worktree" not in command or "git" not in command:
        return
    cwd = event.get("cwd") or os.getcwd()
    for m in SEGMENT.finditer(command):
        base = cwd
        cds = [c for c in CD.finditer(command[:m.start()])]
        if cds:
            d = split(cds[-1].group(1))
            if d:
                base = os.path.join(base, native(os.path.expanduser(d[0])))
        pre = split(m.group("pre")) or []
        if "-C" in pre and pre.index("-C") + 1 < len(pre):
            base = os.path.join(base, native(pre[pre.index("-C") + 1]))
        args = split(m.group("args"))
        if args is None:
            continue
        pos = positionals(args)
        target = pos[0] if m.group("verb") == "add" else (pos[1] if len(pos) > 1 else None)
        if not target:
            continue
        root = main_root(base)
        if root is None:
            continue
        resolved = os.path.normcase(os.path.realpath(os.path.join(base, native(target))))
        if resolved != root and not resolved.startswith(root + os.sep):
            deny(f"Worktree target {target!r} is outside the repository ({root}). The projects "
                 f"folder holds one folder per project — put the worktree inside the repo, at "
                 f"`.claude/worktrees/<name>` (gitignored), e.g. "
                 f"`git worktree add .claude/worktrees/<name> -b <branch>`.")


if __name__ == "__main__":
    main()
