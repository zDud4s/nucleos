#!/usr/bin/env python3
"""Gate impact classifier (design 2026-12-18-gate-por-impacto, D2 layers L0 and L1, D5 log).

Given B (the branch diff against the merge-base) and M (the master delta, merge-base..tip), says
per test group of nucleos.tests.yaml whether the group's result on the combined tree is already
proved by the two separate gates:

  independent  proved: B or M leaves the group's inputs untouched (L0), so the combination equals a
               tree that already passed. Nothing to run.
  affected     both sides touch the group and at least one declared scanner (a test that sweeps a
               set of files) has inputs both sides touch (L1). `scanners` lists them. It is NOT a
               proof that the rest of the group is fine: `exhaustive` is false until L2/L3 exist,
               so a consumer that needs a proof must treat it as `unknown` for the remainder.
  unknown      anything else. Every doubt lands here: the yaml was edited, a file has no owner, the
               yaml or gate-diff.sh could not be read.

The classifier only ever proves independence. Stdlib only. Groups, scanners and `no_test` come from
nucleos.tests.yaml; a group without a `scanners` key falls back to SEED_SCANNERS below until the yaml
carries them. The crate closure comes from `scripts/gate-diff.sh --dry-run` (fed B or M through
NUCLEOS_GATE_PATHS_FILE).

Usage: scripts/gate-impact.py [--root DIR] [--yaml FILE] [--base-ref REF] [--branch-ref HEAD]
                              [--master-ref REF] [--log FILE | --no-log] [--no-gate-diff]
Writes the verdicts as JSON on stdout and appends one JSONL line per group to the D5 log
(--log, else $NUCLEOS_GATE_IMPACT_LOG, else $NUCLEOS_DATA_DIR/gate-impact.jsonl,
else ~/.nucleos/gate-impact.jsonl).
"""
import argparse
import datetime
import json
import os
import re
import subprocess
import sys
import tempfile

INDEPENDENT, AFFECTED, UNKNOWN = "independent", "affected", "unknown"

# Scanners used for a group whose yaml entry has no `scanners` key. A leading `~` on an input means
# "structural only": a file added, removed or renamed that matches (not a plain edit).
SEED_SCANNERS = {
    "core": [
        {"name": "migrations", "test": "binary(migration_numbers)", "inputs": ["core/migrations/**"]},
        {"name": "module-map", "test": "binary(module_map)",
         "inputs": ["core/MODULE_MAP.md", "~core/**/*.rs"]},
        {"name": "route-index", "test": "python scripts/route_index_gate.py",
         "inputs": ["core/src/http.rs", "core/src/http/**", "core/src/route_index/**"]},
        {"name": "settings-snapshots", "test": "test(/^settings::schema::/)",
         "inputs": ["core/src/settings/snapshots/**", "core/src/settings/schema.rs"]},
        {"name": "mcp-tools", "test": "test(every_offered_tool_can_be_dispatched)",
         "inputs": ["core/src/mcp_tools.rs"]},
    ],
    "shell": [
        {"name": "phone-css", "test": "vitest run src/phone-css.test.ts", "inputs": ["shell/src/**/*.css"]},
        {"name": "shell-routes", "test": "vitest run src/router.test.tsx",
         "inputs": ["shell/src/router.tsx", "shell/src/app/nav/**"]},
    ],
    "hooks": [
        {"name": "repo-invariants", "test": "python scripts/check_invariants.py", "inputs": ["**"]},
    ],
}

# ---------------------------------------------------------------- yaml subset


class YamlError(ValueError):
    pass


def _strip_comment(line):
    quote = None
    for i, ch in enumerate(line):
        if quote:
            if ch == quote:
                quote = None
        elif ch in "'\"":
            quote = ch
        elif ch == "#" and (i == 0 or line[i - 1] in " \t"):
            return line[:i]
    return line


def _split_top(text, sep):
    """Split on `sep` outside quotes and brackets."""
    parts, depth, quote, cur = [], 0, None, []
    for ch in text:
        if quote:
            cur.append(ch)
            if ch == quote:
                quote = None
        elif ch in "'\"":
            quote = ch
            cur.append(ch)
        elif ch in "[{":
            depth += 1
            cur.append(ch)
        elif ch in "]}":
            depth -= 1
            cur.append(ch)
        elif ch == sep and depth == 0:
            parts.append("".join(cur))
            cur = []
        else:
            cur.append(ch)
    parts.append("".join(cur))
    return parts


def _find_key_colon(text):
    quote, depth = None, 0
    for i, ch in enumerate(text):
        if quote:
            if ch == quote:
                quote = None
        elif ch in "'\"":
            quote = ch
        elif ch in "[{":
            depth += 1
        elif ch in "]}":
            depth -= 1
        elif ch == ":" and depth == 0 and (i + 1 == len(text) or text[i + 1] == " "):
            return i
    return -1


def _scalar(text):
    text = text.strip()
    if not text:
        return None
    if text[0] == "[" and text[-1] == "]":
        inner = text[1:-1].strip()
        return [_scalar(p) for p in _split_top(inner, ",") if p.strip()] if inner else []
    if text[0] == "{" and text[-1] == "}":
        inner = text[1:-1].strip()
        out = {}
        for part in _split_top(inner, ",") if inner else []:
            if not part.strip():
                continue
            at = _find_key_colon(part.strip())
            if at < 0:
                raise YamlError("bad flow mapping: " + text)
            out[_unquote(part.strip()[:at])] = _scalar(part.strip()[at + 1:])
        return out
    if text[0] in "[{":
        raise YamlError("unterminated flow value: " + text)
    if text[0] in "'\"":
        if len(text) < 2 or text[-1] != text[0]:
            raise YamlError("unterminated quote: " + text)
        return _unquote(text)
    if text in ("true", "false"):
        return text == "true"
    if re.fullmatch(r"-?\d+", text):
        return int(text)
    return text


def _unquote(text):
    text = text.strip()
    if len(text) >= 2 and text[0] in "'\"" and text[-1] == text[0]:
        return text[1:-1].replace("''", "'") if text[0] == "'" else text[1:-1]
    return text


def parse_yaml(text):
    """The block/flow subset nucleos.tests.yaml uses. Anything else raises YamlError."""
    rows = []
    for raw in text.splitlines():
        line = _strip_comment(raw).rstrip()
        if not line.strip():
            continue
        if line[: len(line) - len(line.lstrip())].count("\t"):
            raise YamlError("tab indentation")
        rows.append([len(line) - len(line.lstrip(" ")), line.strip()])
    pos = [0]

    def is_item(content):
        return content == "-" or content.startswith("- ")

    def block(indent):
        return seq(indent) if is_item(rows[pos[0]][1]) else mapping(indent)

    def seq(indent):
        out = []
        while pos[0] < len(rows) and rows[pos[0]][0] == indent and is_item(rows[pos[0]][1]):
            content = rows[pos[0]][1][1:]
            rest = content.lstrip(" ")
            if not rest:
                pos[0] += 1
                if pos[0] < len(rows) and rows[pos[0]][0] > indent:
                    out.append(block(rows[pos[0]][0]))
                else:
                    out.append(None)
                continue
            col = indent + 1 + (len(content) - len(rest))
            if rest[0] not in "[{'\"" and _find_key_colon(rest) >= 0:
                rows[pos[0]] = [col, rest]
                out.append(mapping(col))
            else:
                out.append(_scalar(rest))
                pos[0] += 1
        return out

    def mapping(indent):
        out = {}
        while pos[0] < len(rows) and rows[pos[0]][0] == indent and not is_item(rows[pos[0]][1]):
            content = rows[pos[0]][1]
            at = _find_key_colon(content)
            if at < 0:
                raise YamlError("not a mapping line: " + content)
            key, value = _unquote(content[:at]), content[at + 1:].strip()
            pos[0] += 1
            if value:
                out[key] = _scalar(value)
            elif pos[0] < len(rows) and (
                rows[pos[0]][0] > indent or (rows[pos[0]][0] == indent and is_item(rows[pos[0]][1]))
            ):
                out[key] = block(rows[pos[0]][0])
            else:
                out[key] = None
        if pos[0] < len(rows) and rows[pos[0]][0] > indent:
            raise YamlError("unexpected indentation: " + rows[pos[0]][1])
        return out

    if not rows:
        return {}
    result = block(rows[0][0])
    if pos[0] != len(rows):
        raise YamlError("trailing content: " + rows[pos[0]][1])
    return result


def load_map(text):
    """(groups, no_test, full_sweep) from the yaml text; raises YamlError/KeyError/TypeError."""
    doc = parse_yaml(text)
    tests = doc["tests"]
    groups = {}
    for name, g in tests["groups"].items():
        if not isinstance(g, dict):
            raise YamlError("group %s is not a mapping" % name)
        entry = {
            "paths": _strs(g.get("paths")),
            "reads": _strs(g.get("reads")),
            "scanners": None,
        }
        if "scanners" in g:
            entry["scanners"] = []
            for s in g["scanners"] or []:
                if not isinstance(s, dict) or not {"name", "test", "inputs"} <= set(s):
                    raise YamlError("group %s: bad scanner %r" % (name, s))
                entry["scanners"].append(
                    {"name": str(s["name"]), "test": str(s["test"]), "inputs": _strs(s["inputs"])}
                )
        groups[name] = entry
    return groups, _strs(tests.get("no_test")), _strs(tests.get("full_sweep"))


def _strs(value):
    if value is None:
        return []
    if not isinstance(value, list) or not all(isinstance(v, str) for v in value):
        raise YamlError("expected a list of strings, got %r" % (value,))
    return list(value)


# ---------------------------------------------------------------- matching


def _regex(pattern):
    out, i = [], 0
    while i < len(pattern):
        if pattern.startswith("**/", i):
            out.append("(?:.*/)?")
            i += 3
        elif pattern.startswith("**", i):
            out.append(".*")
            i += 2
        elif pattern[i] == "*":
            out.append("[^/]*")
            i += 1
        elif pattern[i] == "?":
            out.append("[^/]")
            i += 1
        else:
            out.append(re.escape(pattern[i]))
            i += 1
    return re.compile("".join(out) + r"\Z")


def matcher(pattern):
    """A predicate over repository paths. Over-matching is the safe direction: a bare path also
    matches everything beneath it, a trailing slash is a directory prefix."""
    pattern = pattern[2:] if pattern.startswith("./") else pattern
    if pattern.endswith("/"):
        return lambda p, pre=pattern: p.startswith(pre)
    if any(c in pattern for c in "*?"):
        rx = _regex(pattern)
        return lambda p, rx=rx: rx.match(p) is not None
    return lambda p, pat=pattern: p == pat or p.startswith(pat + "/")


def _any(patterns, path):
    return any(matcher(p)(path) for p in patterns)


class Change:
    """One changed path: status is A (added or copied), D, M, or R (both ends of a rename)."""

    def __init__(self, status, path):
        self.status, self.path = status, path

    def structural(self):
        return self.status in ("A", "D", "R")

    def __repr__(self):
        return "Change(%r, %r)" % (self.status, self.path)


def parse_name_status(text):
    out = []
    for line in text.splitlines():
        cols = line.split("\t")
        if len(cols) < 2 or not cols[0]:
            continue
        kind = cols[0][0]
        if kind in "RC":
            if kind == "R" and len(cols) >= 3:
                out.append(Change("R", cols[1]))
                out.append(Change("R", cols[2]))
            elif len(cols) >= 3:
                out.append(Change("A", cols[2]))
        elif kind in "ADM":
            out.append(Change(kind, cols[1]))
        else:  # T, U, X: a change we cannot read; treat as a plain edit of the path
            out.append(Change("M", cols[1]))
    return out


def scanner_touched(scanner, changes):
    for inp in scanner["inputs"]:
        structural = inp.startswith("~")
        m = matcher(inp[1:] if structural else inp)
        if any(m(c.path) and (c.structural() or not structural) for c in changes):
            return True
    return False


# ---------------------------------------------------------------- classification


def classify(b_changes, m_changes, groups, no_test=(), full_sweep=(), yaml_path="nucleos.tests.yaml",
             crate_info=None):
    """Verdict per group. crate_info is None (not consulted) or {"b": info, "m": info, "error": str};
    info = {"targets": [group names gate-diff selects], "crates": [crate names]}."""
    verdicts = {}
    all_changes = list(b_changes) + list(m_changes)
    if any(c.path == yaml_path for c in all_changes):
        return {g: _v(UNKNOWN, "global", "the test map itself is edited") for g in groups}
    if crate_info is not None and crate_info.get("error"):
        crate_info = {"error": crate_info["error"]}

    def owned(path):
        return (any(_any(g["paths"] + g["reads"], path) for g in groups.values())
                or _any(no_test, path) or _any(full_sweep, path))

    def reach(changes, name, group, side):
        """Why the side touches the group's input set ('' when it does not)."""
        inputs = group["paths"] + group["reads"]
        for c in changes:
            if _any(inputs, c.path):
                return c.path
            if _any(full_sweep, c.path):
                return c.path + " (full sweep)"
            if not owned(c.path):
                return c.path + " (no owner)"
        info = (crate_info or {}).get(side)
        if info and name in info["targets"]:
            return "gate-diff selects " + name
        return ""

    for name, group in groups.items():
        rb = reach(b_changes, name, group, "b")
        rm = reach(m_changes, name, group, "m")
        if crate_info is not None and crate_info.get("error"):
            verdicts[name] = _v(UNKNOWN, "L0", "crate closure unreadable: " + crate_info["error"])
        elif not rb or not rm:
            side = "branch" if not rb else "master delta"
            verdicts[name] = _v(INDEPENDENT, "L0", "the %s leaves the group's inputs untouched" % side)
        elif any(not owned(c.path) for c in all_changes):
            verdicts[name] = _v(UNKNOWN, "L1", "a changed file has no owner in the test map (%s / %s)" % (rb, rm))
        else:
            scanners = group["scanners"] if group["scanners"] is not None else SEED_SCANNERS.get(name, [])
            hit = [s for s in scanners
                   if scanner_touched(s, b_changes) and scanner_touched(s, m_changes)]
            if hit:
                v = _v(AFFECTED, "L1", "both sides touch the inputs of: " + ", ".join(s["name"] for s in hit))
                v["scanners"] = [{"name": s["name"], "test": s["test"]} for s in hit]
                v["exhaustive"] = False
                verdicts[name] = v
            else:
                verdicts[name] = _v(UNKNOWN, "L1", "both sides touch the group (%s / %s) and no scanner covers it"
                                    % (rb, rm))
    return verdicts


def _v(verdict, layer, reason):
    return {"verdict": verdict, "layer": layer, "reason": reason}


# ---------------------------------------------------------------- git and gate-diff


def _git(root, *args):
    r = subprocess.run(["git", "-C", root, *args], capture_output=True, text=True, timeout=120)
    if r.returncode != 0:
        raise RuntimeError("git %s: %s" % (" ".join(args), r.stderr.strip()))
    return r.stdout


def integration_branch(root):
    """The branch `git config nucleos.integrationBranch` names, else master."""
    r = subprocess.run(["git", "-C", root, "config", "--get", "nucleos.integrationBranch"],
                       capture_output=True, text=True, timeout=120)
    return r.stdout.strip() or "master"


def diff_changes(root, a, b):
    """Changes from tree-ish a to tree-ish b (commits or trees)."""
    return parse_name_status(_git(root, "diff-tree", "-r", "-M", "--name-status", a, b))


def gate_diff_info(root, changes):
    """Run scripts/gate-diff.sh --dry-run over these paths: {"targets": [...], "crates": [...]}."""
    fd, tmp = tempfile.mkstemp(prefix="gate-impact-", suffix=".txt")
    try:
        with os.fdopen(fd, "w", encoding="utf8", newline="\n") as fh:
            fh.write("\n".join(sorted({c.path for c in changes})) + "\n")
        env = dict(os.environ, NUCLEOS_GATE_PATHS_FILE=tmp)
        r = subprocess.run(["bash", "scripts/gate-diff.sh", "--dry-run"], cwd=root, env=env,
                           capture_output=True, text=True, timeout=300)
    finally:
        try:
            os.unlink(tmp)
        except OSError:
            pass
    if r.returncode != 0:
        raise RuntimeError("gate-diff.sh exit %d: %s" % (r.returncode, r.stderr.strip()[-200:]))
    targets, crates = [], []
    for line in r.stdout.splitlines():
        m = re.match(r"gate-diff: (\w+) <- ", line)
        if m:
            targets.append(m.group(1))
        m = re.match(r"gate-diff: core crates: (.*)", line)
        if m:
            text = m.group(1)
            crates = ["nucleos-base", "nucleos-core", "nucleos-app", "nucleos-http", "nucleos-daemon"] if text.startswith("all four") \
                else text.split()
    return {"targets": targets, "crates": crates}


def crate_closure(root, b_changes, m_changes):
    try:
        return {"b": gate_diff_info(root, b_changes), "m": gate_diff_info(root, m_changes)}
    except (RuntimeError, OSError, subprocess.SubprocessError) as e:
        return {"error": str(e)}


def classify_repo(root, b_changes, m_changes, yaml_file=None, use_gate_diff=True):
    """classify() with the yaml read from the repo; any parse failure makes everything unknown."""
    yaml_file = yaml_file or os.path.join(root, "nucleos.tests.yaml")
    try:
        with open(yaml_file, encoding="utf8") as fh:
            groups, no_test, full_sweep = load_map(fh.read())
    except (OSError, YamlError, KeyError, TypeError, AttributeError) as e:
        return {"*": _v(UNKNOWN, "global", "test map unreadable: %s" % e)}
    info = crate_closure(root, b_changes, m_changes) if use_gate_diff else None
    return classify(b_changes, m_changes, groups, no_test, full_sweep, crate_info=info)


# ---------------------------------------------------------------- D5 log


def default_log_path():
    env = os.environ.get("NUCLEOS_GATE_IMPACT_LOG")
    if env:
        return env
    data = os.environ.get("NUCLEOS_DATA_DIR")
    if data:
        return os.path.join(data, "gate-impact.jsonl")
    return os.path.join(os.path.expanduser("~"), ".nucleos", "gate-impact.jsonl")


def log_verdicts(path, verdicts, base=None, branch=None, master=None):
    """Append one JSONL line per group. Never raises: a log that cannot be written must not change
    the verdict. Returns the number of lines written."""
    ts = datetime.datetime.now(datetime.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    try:
        os.makedirs(os.path.dirname(os.path.abspath(path)), exist_ok=True)
        with open(path, "a", encoding="utf8", newline="\n") as fh:
            for group, v in verdicts.items():
                line = {"ts": ts, "base": base, "branch": branch, "master": master, "group": group,
                        "layer": v["layer"], "verdict": v["verdict"]}
                if v.get("scanners"):
                    line["scanners"] = [s["name"] for s in v["scanners"]]
                fh.write(json.dumps(line, sort_keys=True) + "\n")
        return len(verdicts)
    except OSError:
        return 0


# ---------------------------------------------------------------- cli


def main(argv=None):
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    ap.add_argument("--root", default=os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    ap.add_argument("--yaml")
    ap.add_argument("--base-ref", default=os.environ.get("NUCLEOS_GATE_BASE"),
                    help="the master tip M is measured to")
    ap.add_argument("--branch-ref", default="HEAD")
    ap.add_argument("--master-ref", help="alias of --base-ref")
    ap.add_argument("--log", help="D5 JSONL log path")
    ap.add_argument("--no-log", action="store_true")
    ap.add_argument("--no-gate-diff", action="store_true")
    a = ap.parse_args(argv)
    root = a.root
    try:
        master = a.master_ref or a.base_ref or integration_branch(root)
        mb = _git(root, "merge-base", a.branch_ref, master).strip()
        tip = _git(root, "rev-parse", master).strip()
        head = _git(root, "rev-parse", a.branch_ref).strip()
        b = diff_changes(root, mb, head)
        m = diff_changes(root, mb, tip)
    except (RuntimeError, OSError, subprocess.SubprocessError) as e:
        verdicts = {"*": _v(UNKNOWN, "global", "cannot read the diffs: %s" % e)}
        mb = head = tip = None
    else:
        verdicts = classify_repo(root, b, m, a.yaml, use_gate_diff=not a.no_gate_diff)
    if not a.no_log:
        log_verdicts(a.log or default_log_path(), verdicts, mb, head, tip)
    json.dump({"base": mb, "branch": head, "master": tip, "groups": verdicts}, sys.stdout, indent=2)
    sys.stdout.write("\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
