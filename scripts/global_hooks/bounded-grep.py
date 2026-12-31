"""PreToolUse hook: refuse an unbounded recursive grep run through the shell.

Versioned source: scripts/global_hooks/ in the nucleos repository; installed in ~/.claude/hooks.

Owner decision, 2026-10-22: a week of usage put shell `grep` at ~3x the spend of the Grep tool,
because the shell has no `head_limit`/`output_mode` and dumps every match into the context. A
recursive search (`rg`, `grep -r`, `git grep`) must therefore either go through the Grep tool or
carry a bound: `-l`/`-c`/`-q`/`-m N`, a later `| head`/`| tail`/`| wc`, or a redirect to a file.
Filtering another command's output (`cmd | grep x`) is not a file search and always passes.

Fails open: anything it cannot parse is allowed. String work only, no process and no file.
"""
import json
import os
import re
import shlex
import sys

# The time this guard allows itself inside the hook limit it shares with the dispatcher.
BUDGET_SECONDS = 1

SEARCHERS = {"grep", "egrep", "fgrep", "rg"}
BOUNDING_STAGES = {"head", "tail", "wc"}
BOUNDING_LONG = {"--files-with-matches", "--files-without-match", "--count", "--count-matches",
                 "--quiet", "--max-count", "--files", "--name-only", "--name-status"}
BOUNDING_SHORT = set("lLcqm")
VALUE_SHORT = set("efABCgtTjM")
ENV_ASSIGN = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")


def pipelines(command):
    """Split on unquoted `;`, `&&`, `||` and newlines, then each pipeline on unquoted `|`."""
    out, stages, cur, quote, i = [], [], [], None, 0
    while i < len(command):
        ch = command[i]
        if quote:
            cur.append(ch)
            if ch == quote:
                quote = None
            elif ch == "\\" and quote == '"' and i + 1 < len(command):
                cur.append(command[i + 1])
                i += 1
        elif ch in "\"'":
            quote = ch
            cur.append(ch)
        elif command[i:i + 2] in ("&&", "||") or ch in ";\n":
            stages.append("".join(cur))
            out.append(stages)
            stages, cur = [], []
            if command[i:i + 2] in ("&&", "||"):
                i += 1
        elif ch == "|":
            stages.append("".join(cur))
            cur = []
        else:
            cur.append(ch)
        i += 1
    stages.append("".join(cur))
    out.append(stages)
    return [[s.strip() for s in p if s.strip()] for p in out if any(s.strip() for s in p)]


def words(stage):
    try:
        return shlex.split(stage, posix=True)
    except ValueError:
        return None


def program(ws):
    ws = list(ws)
    while ws and (ENV_ASSIGN.match(ws[0]) or ws[0] in ("command", "time", "nice")):
        ws.pop(0)
    if not ws:
        return None, []
    name = os.path.basename(ws[0].replace("\\", "/")).lower()
    if name.endswith(".exe"):
        name = name[:-4]
    if name == "git" and len(ws) > 1 and ws[1] == "grep":
        return "git grep", ws[2:]
    return name, ws[1:]


def options(args):
    """Yield (long_option, short_flag_chars) per option word; a value-taking short flag that ends
    its cluster (`-e`, `-g`) consumes the next word, so a pattern like `-r` is not read as a flag."""
    skip = False
    for a in args:
        if skip:
            skip = False
        elif a == "--":
            return
        elif a.startswith("--"):
            yield a.split("=", 1)[0], ""
        elif a.startswith("-") and len(a) > 1:
            chars = []
            for i, ch in enumerate(a[1:]):
                if ch in VALUE_SHORT:
                    skip = i == len(a) - 2
                    break
                chars.append(ch)
            yield None, "".join(chars)


def recursive(name, args):
    if name in ("rg", "git grep"):
        return True
    return any(long in ("--recursive", "--dereference-recursive") or set(short) & set("rR")
               for long, short in options(args))


def bounded_flags(args):
    return any(long in BOUNDING_LONG or set(short) & BOUNDING_SHORT for long, short in options(args))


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
    if not re.search(r"\b(rg|grep|egrep|fgrep)\b", command):
        return
    for stages in pipelines(command):
        ws = words(stages[0])
        if ws is None:
            continue
        name, args = program(ws)
        if name not in SEARCHERS and name != "git grep":
            continue
        if not recursive(name, args) or bounded_flags(args):
            continue
        if re.search(r"(^|[^0-9&<])>{1,2}\s*[^&\s]", stages[-1]):
            continue
        later = [program(words(s) or [])[0] for s in stages[1:]]
        if any(p in BOUNDING_STAGES for p in later):
            continue
        deny("Unbounded recursive search through the shell dumps every match into the context. "
             "Use the Grep tool instead (output_mode 'files_with_matches' or 'count' first, then "
             "'content' with head_limit), or the LSP tool (workspaceSymbol / goToDefinition / "
             "findReferences) when looking for a symbol. If the shell is really needed, bound it: "
             "-l, -c or -m N, or pipe into `head -n N`.")


if __name__ == "__main__":
    main()
