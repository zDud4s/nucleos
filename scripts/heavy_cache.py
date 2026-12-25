"""Result cache for the heavy broker (`scripts/heavy.py`).

Measured over 7 days: 205 times the same command ran twice in one worktree within 30 minutes and
exited 0 both times, with the source untouched in between (4.8 h of machine time). The broker's
cargo fingerprint only made the second run cheaper (weight 0); this module skips it.

A command that exited 0 in a FULL run is remembered under
    (normalized argv, source state, result-relevant env, toolchain)
and the same key again returns 0 without queueing, taking a token or a worktree lock. The worktree
path is not part of the key (another worktree with the same git tree hits); inside env values it
becomes a placeholder, and the target-dir variables are left out.

Source state: the git TREE id of the worktree's content as it is on disk, i.e. tracked changes,
deletions and untracked files that .gitignore does not hide. Computed with a temporary copy of the
worktree's own index (`GIT_INDEX_FILE=<copy>`, `git add -A`, `git write-tree`): the copy keeps the
stat cache, so only changed files are re-hashed (~60 ms here; a fresh `read-tree HEAD` index
re-hashes everything, ~360 ms). It is the tree, not HEAD: a commit of verified content leaves the
tree as it was and rightly still hits; HEAD is stored in the entry for the record. Ignored files
(target/, node_modules/) are not part of the state.

Never cached: a failure (and it drops the key's entry), a narrowed (failed-first) success, an
interrupted run, a run whose source state changed while it ran. A failed-first record of this
worktree+argv blocks a hit only while the worktree is still in the state it was recorded in.

The daemon's final gate (NUCLEOS_HEAVY_FULL=1, or a postgate-/integration- tree): only an
unfiltered `cargo clippy`, `cargo nextest run` or `cargo test` whose toolchain fingerprint has no
UNKNOWN part looks up (outcome `hit_full` / `miss_full`) and stores its own green; any other
command there (a test filter, `-E`, a non-cargo runner, an unknown toolchain) really runs and
stores nothing (`skip_full`). See `final_replayable`.

Switches (environment):
  NUCLEOS_HEAVY_CACHE=0   off: no lookup, no store
  NUCLEOS_HEAVY_FORCE=1   run this once anyway (a success still refreshes the entry)
State: <broker state dir>/rescache/<sha256 of the key>.json, at most MAX_ENTRIES, TTL_S each.
"""

from __future__ import annotations

import collections
import hashlib
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

# Source state does not cover the toolchain, the module caches or the network; an entry is a
# statement about a moment. 12 h is a working half-day: long enough to span an agent session and
# its re-verifications, short enough that a toolchain/dependency drift cannot hide for a day.
TTL_S = 12 * 3600
MAX_ENTRIES = 300
# A red verdict (G6) is a shorter statement than a green one: a flaky test or a full disk would
# otherwise stay red for half a day. 2 h spans a fix loop; anything changed in the tree misses.
RED_TTL_S = 2 * 3600
INFRA_CODES = frozenset({75, 76})  # the broker's own "nothing was measured" exits
TAIL_LINES = 40
TAIL_CHARS = 6000
_KEEP_SEGMENTS = 600

_ENV_EXACT = {
    "CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR", "CARGO_BUILD_TARGET", "RUSTFLAGS",
    "RUSTDOCFLAGS", "CARGO_ENCODED_RUSTFLAGS", "RUSTC", "RUSTUP_TOOLCHAIN", "GOFLAGS", "GOOS",
    "GOARCH", "CGO_ENABLED", "GOTOOLCHAIN", "GOEXPERIMENT", "NODE_ENV", "CI", "RUST_TEST_THREADS",
    "RUST_MIN_STACK",
}
_ENV_PREFIX = ("CARGO_PROFILE_", "CARGO_FEATURES", "CARGO_BUILD_", "VITE_", "NUCLEOS_")
_ENV_SKIP_PREFIX = ("NUCLEOS_HEAVY",)
_ANSI = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")


def disabled(environ=None) -> bool:
    return (environ if environ is not None else os.environ).get("NUCLEOS_HEAVY_CACHE") == "0"


def forced(environ=None) -> bool:
    return (environ if environ is not None else os.environ).get("NUCLEOS_HEAVY_FORCE") == "1"


# Matches the old `/.nucleos/worktrees/<kind>-*` and the daemon's `/.nucleos-trees/<project>/<kind>-*`.
_FINAL_GATE_TREE = re.compile(
    r"/\.nucleos/worktrees/(?:postgate|integration)-[^/]+(?:/|$)"
    r"|/\.nucleos-trees/[^/]+/(?:postgate|integration)-[^/]+(?:/|$)"
)


def final_gate_tree(cwd) -> bool:
    """A cwd inside the daemon's post-gate or integration tree: the final gate. It must really
    run, whoever calls it (scripts/gates.sh exports NUCLEOS_HEAVY_FULL=1 there too, but the outer
    broker looks the command up before gates.sh runs)."""
    try:
        return _FINAL_GATE_TREE.search(os.path.realpath(cwd).replace("\\", "/") + "/") is not None
    except (OSError, ValueError, TypeError):
        return False


def full_forced(environ=None, cwd=None) -> bool:
    env = environ if environ is not None else os.environ
    if "NUCLEOS_HEAVY_FULL" in env:
        return env.get("NUCLEOS_HEAVY_FULL") == "1"
    return cwd is not None and final_gate_tree(cwd)


# ------------------------------------------------------------------ argv


def _prog(argv: list[str]) -> str:
    base = os.path.basename(argv[0]).lower() if argv else ""
    for ext in (".exe", ".cmd", ".bat", ".ps1"):
        if base.endswith(ext):
            return base[: -len(ext)]
    return base


def normalize(argv: list[str]) -> list[str]:
    return [_prog(argv)] + list(argv[1:])


def _words(args: list[str]) -> list[str]:
    return [a for a in args if not a.startswith(("-", "+"))]


def in_family(argv: list[str]) -> bool:
    """Commands whose log row gets a source state: cargo, go, npm, npx, gates.sh."""
    if not argv:
        return False
    prog = _prog(argv)
    if prog in ("cargo", "go", "npm", "npx", "pnpm", "yarn"):
        return True
    return prog in ("bash", "sh") and any(a.replace("\\", "/").endswith("gates.sh")
                                          for a in argv[1:3])


def cacheable(argv: list[str]) -> bool:
    """Verification commands only: their whole product is the exit code. A build, an install or a
    generator leaves files behind that a skipped run would not."""
    if not in_family(argv):
        return False
    prog, rest = _prog(argv), list(argv[1:])
    if any(a in ("--watch", "-watch", "--fix", "--write", "--no-run") for a in rest):
        return False
    words = _words(rest)
    if prog == "cargo":
        return bool(words) and words[0] in ("check", "clippy", "test", "nextest", "t", "c")
    if prog == "go":
        if any(a.split("=")[0] in ("-bench", "-fuzz", "-cpuprofile", "-memprofile", "-o")
               for a in rest):
            return False
        return bool(words) and words[0] in ("vet", "test")
    if prog in ("npm", "pnpm", "yarn"):
        if words[:1] == ["test"]:
            return True
        return (words[:1] == ["run"] and len(words) > 1
                and re.match(r"(test|lint|typecheck|check|tsc)", words[1]) is not None)
    if prog == "npx":
        if words[:1] == ["vitest"]:
            return "run" in words[1:] or "--run" in rest
        return words[:1] in (["tsc"], ["eslint"], ["jest"], ["prettier"]) and (
            words[0] != "prettier" or "--check" in rest)
    # bash scripts/gates.sh is not cached: it picks its targets from a merge-base diff, and the
    # outer lookup runs before it exports NUCLEOS_HEAVY_FULL. Its inner commands cache.
    return False


_FILTER_FLAGS = ("-E", "--filter-expr", "--filterset", "--partition", "--skip", "--exact")


def final_replayable(argv: list[str], parts: dict | None) -> bool:
    """May a final-gate run (NUCLEOS_HEAVY_FULL=1 / postgate- / integration- tree) replay an exact
    green of its key and store its own? Only `cargo clippy ...`, `cargo nextest run ...` and
    `cargo test ...` that select no test subset (no positional test-name filter before or after
    `--`, none of _FILTER_FLAGS), with every toolchain fingerprint part known. clippy's `--`
    carries lint flags, not filters, so it is not inspected."""
    if not argv or _prog(argv) != "cargo" or not cacheable(argv) or _has_unknown(parts or {}):
        return False
    pre, post = list(argv[1:]), []
    if "--" in pre:
        i = pre.index("--")
        pre, post = pre[:i], pre[i + 1:]
    try:
        import heavy_failfirst as ff  # type: ignore

        cargo_vf, libtest_vf = set(ff._CARGO_VALUE_FLAGS), set(ff._LIBTEST_VALUE_FLAGS)
        positionals = ff._positionals
    except (ImportError, AttributeError):
        return False
    words = positionals(pre, cargo_vf)
    if words[:1] == ["clippy"]:
        return len(words) == 1
    if any(a.split("=")[0] in _FILTER_FLAGS for a in pre + post):
        return False
    if words[:2] in (["nextest", "run"], ["nextest", "r"]):
        rest = words[2:]
    elif words[:1] in (["test"], ["t"]):
        rest = words[1:]
    else:
        return False
    return not rest and not positionals(post, libtest_vf)


def _has_unknown(obj) -> bool:
    if isinstance(obj, dict):
        return any(_has_unknown(v) for v in obj.values())
    return obj == UNKNOWN


# ------------------------------------------------------------------ source state


def _git(cwd: str, *args: str, env=None) -> bytes | None:
    try:
        out = subprocess.run(["git", "-c", "core.quotepath=off", *args], cwd=cwd, env=env,
                             capture_output=True, timeout=60)
    except (OSError, subprocess.SubprocessError):
        return None
    return out.stdout if out.returncode == 0 else None


def source_state(cwd: str) -> tuple[str, str] | None:
    """(tree id of the worktree's content on disk, HEAD) or None when git cannot say."""
    top = _git(cwd, "rev-parse", "--show-toplevel")
    if not top:
        return None
    top_s = top.decode("utf-8", "replace").strip()
    head = (_git(top_s, "rev-parse", "HEAD") or b"").decode().strip()
    idx = _git(top_s, "rev-parse", "--path-format=absolute", "--git-path", "index")
    tmpdir = tempfile.mkdtemp(prefix="heavy-idx-")
    try:
        tmp = os.path.join(tmpdir, "index")
        src = idx.decode("utf-8", "replace").strip() if idx else ""
        env = dict(os.environ, GIT_INDEX_FILE=tmp)
        if src and os.path.isfile(src):
            # Keeps the stat cache: only changed files are re-hashed. copy2 keeps the index's
            # mtime too: git rehashes entries not older than it ("racy"), and a fresh mtime would
            # let a same-size edit inside one timestamp tick pass as unchanged.
            shutil.copy2(src, tmp)
        elif head:
            if _git(top_s, "read-tree", "HEAD", env=env) is None:
                return None
        if _git(top_s, "add", "-A", env=env) is None:
            return None
        tree = _git(top_s, "write-tree", env=env)
        return (tree.decode().strip(), head) if tree else None
    except OSError:
        return None
    finally:
        shutil.rmtree(tmpdir, ignore_errors=True)


def env_part(environ=None) -> dict:
    environ = environ if environ is not None else os.environ
    out = {}
    for k, v in environ.items():
        if k in _ENV_EXACT or (k.startswith(_ENV_PREFIX) and not k.startswith(_ENV_SKIP_PREFIX)):
            out[k] = v
    return out


_KEY_SKIP_ENV = ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR")  # per-worktree, not a result input
_WT_PLACEHOLDER = "<worktree>"


def _key_env(cwd: str, environ=None) -> dict:
    """The env part of the key: no target dir, and the worktree path inside a value becomes a
    placeholder, so the same tree in another worktree keys the same."""
    paths = {os.path.realpath(cwd), os.path.abspath(cwd), str(cwd)}
    spellings = set()
    for p in paths:
        spellings.add(p)
        spellings.add(p.replace("\\", "/"))
    ordered = sorted((s for s in spellings if s), key=len, reverse=True)
    out = {}
    for k, v in env_part(environ).items():
        if k in _KEY_SKIP_ENV:
            continue
        for s in ordered:
            v = re.sub(re.escape(s), _WT_PLACEHOLDER, v, flags=re.I if os.name == "nt" else 0)
        out[k] = v
    return out


def _key(cwd: str, argv: list[str], tree: str, environ=None, toolchain=None) -> str:
    blob = json.dumps([normalize(argv), tree, _key_env(cwd, environ), toolchain or {}],
                      sort_keys=True)
    return hashlib.sha256(blob.encode("utf-8")).hexdigest()[:32]


# ------------------------------------------------------------------ toolchain fingerprint

UNKNOWN = "unknown"
_TC_MEMO: dict = {}  # per process: one command per broker process, so this is one entry


def _stat_id(path, notes: list[str]) -> str:
    """`size:mtime_ns` of a file, or the stable UNKNOWN marker (noted, never raised)."""
    try:
        st = os.stat(path)
        return f"{st.st_size}:{st.st_mtime_ns}"
    except (OSError, TypeError, ValueError) as exc:
        notes.append(f"cannot stat {path}: {type(exc).__name__}")
        return UNKNOWN


def _which(name: str, environ) -> str | None:
    try:
        return shutil.which(name, path=environ.get("PATH"))
    except Exception:
        return None


def _walk_up(cwd: str, names: tuple[str, ...]) -> str | None:
    d = os.path.realpath(cwd)
    while True:
        for n in names:
            p = os.path.join(d, n)
            if os.path.isfile(p):
                return p
        parent = os.path.dirname(d)
        if parent == d:
            return None
        d = parent


def _read(path: str, notes: list[str]) -> str | None:
    try:
        with open(path, encoding="utf-8", errors="replace") as f:
            return f.read(65536)
    except OSError as exc:
        notes.append(f"cannot read {path}: {type(exc).__name__}")
        return None


def _rustup_toolchain_name(env_name, tc_text, settings_text) -> str | None:
    if env_name:
        return env_name
    if tc_text:
        m = re.search(r'^\s*channel\s*=\s*"([^"]+)"', tc_text, re.M)
        if m:
            return m.group(1)
        first = tc_text.strip().splitlines()[0].strip() if tc_text.strip() else ""
        if first and "=" not in first and not first.startswith("["):
            return first
    if settings_text:
        m = re.search(r'^\s*default_toolchain\s*=\s*"([^"]+)"', settings_text, re.M)
        if m:
            return m.group(1)
    return None


def _active_rustc(home: str, name: str) -> str | None:
    tcs = os.path.join(home, "toolchains")
    exe = "rustc.exe" if os.name == "nt" else "rustc"
    cands = [os.path.join(tcs, name, "bin", exe)]
    try:
        for d in sorted(os.listdir(tcs)):
            if d.startswith(name + "-"):
                cands.append(os.path.join(tcs, d, "bin", exe))
    except OSError:
        pass
    return next((c for c in cands if os.path.isfile(c)), None)


def toolchain_parts(argv: list[str], cwd: str, environ=None) -> tuple[dict, list[str]]:
    """Cheap fingerprint of the toolchain the command will use, from stat() and small file reads
    only (never `rustc -V`). Returns (parts, notes); a part that cannot be read is UNKNOWN."""
    environ = environ if environ is not None else os.environ
    notes: list[str] = []
    prog = _prog(argv)
    parts: dict = {}
    exe = _which(argv[0], environ) if argv else None
    parts["exe"] = _stat_id(exe, notes) if exe else UNKNOWN
    if not exe:
        notes.append(f"cannot resolve {argv[0] if argv else '?'}")
    if prog == "cargo":
        rustc = environ.get("RUSTC") or _which("rustc", environ)
        parts["rustc"] = _stat_id(rustc, notes) if rustc else UNKNOWN
        tcfile = _walk_up(cwd, ("rust-toolchain.toml", "rust-toolchain"))
        tc_text = _read(tcfile, notes) if tcfile else None
        if tc_text is not None:
            parts["toolchain_file"] = hashlib.sha256(tc_text.encode("utf-8")).hexdigest()[:16]
        env_name = environ.get("RUSTUP_TOOLCHAIN")
        parts["rustup_toolchain"] = env_name or ""
        home = environ.get("RUSTUP_HOME") or os.path.join(os.path.expanduser("~"), ".rustup")
        settings = os.path.join(home, "settings.toml")
        settings_text = None
        if os.path.isfile(settings):
            parts["rustup_settings"] = _stat_id(settings, notes)
            settings_text = _read(settings, notes)
        name = _rustup_toolchain_name(env_name, tc_text, settings_text)
        if name:
            real = _active_rustc(home, name)
            if real:
                parts["active_rustc"] = _stat_id(real, notes)
    elif prog == "go":
        parts["gotoolchain"] = environ.get("GOTOOLCHAIN", "")
        gomod = _walk_up(cwd, ("go.mod",))
        text = _read(gomod, notes) if gomod else None
        m = re.search(r"^\s*toolchain\s+(\S+)", text or "", re.M)
        parts["gomod_toolchain"] = m.group(1) if m else ""
    elif prog in ("npm", "npx", "pnpm", "yarn", "node"):
        node = _which("node", environ)
        parts["node"] = _stat_id(node, notes) if node else UNKNOWN
    return parts, notes


def toolchain_fp(argv: list[str], cwd: str, environ=None) -> tuple[dict, list[str], float]:
    """(parts, notes, ms), memoized per process; ms is the cost of the real computation."""
    k = (tuple(argv[:1]), os.path.realpath(cwd))
    if environ is None and k in _TC_MEMO:
        parts, notes, _ = _TC_MEMO[k]
        return parts, notes, 0.0
    t = time.perf_counter()
    try:
        parts, notes = toolchain_parts(argv, cwd, environ)
    except Exception as exc:  # fail-open: a stable marker, never a crash
        parts, notes = {"all": UNKNOWN}, [f"toolchain fingerprint failed: {type(exc).__name__}"]
    ms = (time.perf_counter() - t) * 1000.0
    if environ is None:
        _TC_MEMO[k] = (parts, notes, ms)
    return parts, notes, ms


def _digest(obj) -> str:
    return hashlib.sha256(json.dumps(obj, sort_keys=True).encode("utf-8")).hexdigest()[:16]


def _index_path(directory: Path, cwd: str, argv: list[str]) -> Path:
    wt = os.path.normcase(os.path.realpath(cwd))
    h = hashlib.sha256(json.dumps([wt, normalize(argv)]).encode("utf-8")).hexdigest()[:32]
    return _dir(directory) / "index" / f"{h}.json"


def _classify_miss(directory: Path, cwd: str, argv: list[str], comps: dict) -> str:
    """Which key component changed since the last lookup of this path+argv."""
    try:
        old = json.loads(_index_path(directory, cwd, argv).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return "miss_none"
    if not isinstance(old, dict):
        return "miss_none"
    for name, out in (("src", "miss_src"), ("toolchain", "miss_toolchain"), ("env", "miss_env")):
        if old.get(name) != comps.get(name):
            return out
    return "miss_none"


def _write_index(directory: Path, cwd: str, argv: list[str], comps: dict) -> None:
    p = _index_path(directory, cwd, argv)
    try:
        if json.loads(p.read_text(encoding="utf-8")) == comps:
            return
    except (OSError, ValueError):
        pass
    p.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.with_name(p.name + f".{os.getpid()}.tmp")
    tmp.write_text(json.dumps(comps), encoding="utf-8")
    os.replace(tmp, p)


# ------------------------------------------------------------------ store


def _dir(directory: Path) -> Path:
    return Path(directory) / "rescache"


def _entry_path(directory: Path, key: str) -> Path:
    return _dir(directory) / f"{key}.json"


def _load(directory: Path, key: str) -> dict | None:
    try:
        rec = json.loads(_entry_path(directory, key).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(rec, dict) or rec.get("exit") != 0:
        return None
    if time.time() - float(rec.get("ts") or 0) > TTL_S:
        return None
    return rec


def skip_known_red(environ=None) -> bool:
    """Flag `gates.skip_known_red` (default on in gates); `NUCLEOS_GATES_SKIP_KNOWN_RED=0` turns
    it off. Only a gate's runs take part: scripts/gates.sh exports NUCLEOS_HEAVY_KNOWN_RED=1, so a
    plain agent run keeps narrowing to its failed tests (heavy_failfirst) instead of replaying."""
    env = environ if environ is not None else os.environ
    return (env.get("NUCLEOS_HEAVY_KNOWN_RED") == "1"
            and env.get("NUCLEOS_GATES_SKIP_KNOWN_RED") != "0")


def red_code(code: int) -> bool:
    """An exit that says something about the code: a plain failure. Not a signal or a timeout
    (>= 124) and not the broker's own infrastructure exits (75/76)."""
    return 0 < code < 124 and code not in INFRA_CODES


def _red_path(directory: Path, key: str) -> Path:
    return _dir(directory) / f"red-{key}.json"


def _load_red(directory: Path, key: str) -> dict | None:
    try:
        rec = json.loads(_red_path(directory, key).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if not isinstance(rec, dict) or not red_code(int(rec.get("exit") or 0)):
        return None
    if time.time() - float(rec.get("ts") or 0) > RED_TTL_S:
        return None
    return rec


def _drop(directory: Path, key: str) -> None:
    for p in (_entry_path(directory, key), _red_path(directory, key)):
        try:
            p.unlink()
        except OSError:
            pass


def _prune(directory: Path) -> None:
    files = []
    for p in _dir(directory).glob("*.json"):
        try:
            files.append((p.stat().st_mtime, p))
        except OSError:
            pass
    files.sort()
    now = time.time()
    keep = []
    for m, p in files:
        if now - m > TTL_S:
            p.unlink(missing_ok=True)
        else:
            keep.append(p)
    for p in keep[: max(0, len(keep) - MAX_ENTRIES)]:
        p.unlink(missing_ok=True)


def _store(directory: Path, key: str, rec: dict) -> None:
    p = _entry_path(directory, key)
    p.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.with_name(p.name + f".{os.getpid()}.tmp")
    tmp.write_text(json.dumps(rec), encoding="utf-8")
    os.replace(tmp, p)
    _prune(directory)


def _tail(segments) -> str:
    text = b"".join(s for s in segments if not (s.endswith(b"\r") and b"\n" not in s))
    lines = _ANSI.sub("", text.decode("utf-8", "replace")).replace("\r\n", "\n").split("\n")
    while lines and not lines[-1].strip():
        lines.pop()
    return "\n".join(lines[-TAIL_LINES:])[-TAIL_CHARS:]


# ------------------------------------------------------------------ the broker's hook


class Plan:
    """`hit` (the stored entry, when the run can be skipped), `state` (tree id or None), `tap`
    for the output and `finish` after the run."""

    def __init__(self, directory, cwd, argv, err, out) -> None:
        self.directory, self.cwd, self.argv, self.err, self.out = directory, cwd, argv, err, out
        self.environ = None  # the lookup's env (None: os.environ), reused by `finish`
        self.red_stored = False  # a full failure was remembered as a known-red verdict (G6)
        self.hit: dict | None = None
        self.state: str | None = None
        self.head: str = ""
        self.key: str | None = None
        self.store = False  # a full success of this run may be remembered
        self.outcome: str | None = None  # lookup outcome, logged as `cache`
        self.store_outcome: str | None = None  # `store` / `store_skip_fail`, logged as `cache_store`
        self.key_ms: float | None = None
        self.fp_ms: float | None = None
        self._segs: collections.deque = collections.deque(maxlen=_KEEP_SEGMENTS)
        self.tap = None

    def _feed(self, seg: bytes) -> None:
        self._segs.append(seg)

    def say(self, text: str) -> None:
        try:
            self.err.write(f"heavy: cache: {text}\n")
            self.err.flush()
        except Exception:
            pass

    def replay(self) -> None:
        """Tell the caller why nothing ran, then show what the recorded run ended with."""
        rec = self.hit or {}
        when = time.strftime("%Y-%m-%d %H:%M:%S", time.localtime(float(rec.get("ts") or 0)))
        age = int(max(0, time.time() - float(rec.get("ts") or 0)) // 60)
        code = int(rec.get("exit") or 0)
        if code != 0:
            self._replay_red(rec, code, when, age)
            return
        self.say(f"CACHED result, nothing ran: this exact command exited 0 at {when} ({age} min "
                 f"ago) on the identical source state (tree {str(self.state)[:12]}). Force a run "
                 "with NUCLEOS_HEAVY_FORCE=1 (or turn the cache off with NUCLEOS_HEAVY_CACHE=0).")
        tail = rec.get("tail") or ""
        try:
            if tail:
                self.err.write("heavy: cache: --- tail of the recorded output ---\n")
                self.out.write(tail + "\n")
                self.out.flush()
                self.err.write("heavy: cache: --- end of recorded output ---\n")
            self.err.flush()
        except Exception:
            pass

    def _replay_red(self, rec: dict, code: int, when: str, age: int) -> None:
        """G6: the stored red verdict of this exact source state. Nothing runs; the caller gets
        the recorded exit code (the broker calls `replay` before any queue, token or lock, so
        leaving through SystemExit here holds nothing)."""
        self.say(f"KNOWN RED, nothing ran: this exact command exited {code} at {when} ({age} min "
                 f"ago) on the identical source state (tree {str(self.state)[:12]}). Change the "
                 "source, or force a run with NUCLEOS_HEAVY_FORCE=1 (or "
                 "NUCLEOS_GATES_SKIP_KNOWN_RED=0).")
        tail = rec.get("tail") or ""
        try:
            if tail:
                self.err.write("heavy: cache: --- tail of the recorded output ---\n")
                self.out.write(tail + "\n")
                self.out.flush()
                self.err.write("heavy: cache: --- end of recorded output ---\n")
            self.err.flush()
        except Exception:
            pass
        raise SystemExit(code)

    def log_fields(self) -> dict:
        """Fields for this command's log.jsonl row (empty outside the cache family)."""
        if self.outcome is None:
            return {}
        out = {"cache": self.outcome}
        if self.key_ms is not None:
            out["cache_key_ms"] = round(self.key_ms, 2)
        if self.fp_ms is not None:
            out["toolchain_fp_ms"] = round(self.fp_ms, 2)
        if self.store_outcome:
            out["cache_store"] = self.store_outcome
        if self.red_stored:
            out["cache_red"] = "stored"
        if self.hit is not None and self.hit.get("run_s") is not None:
            out["cache_saved_s"] = round(float(self.hit["run_s"]), 3)
        return out

    def _store_red(self, code: int, run_s: float | None) -> None:
        """G6: remember a full failure under the key, only if the tree is still the one it ran on."""
        now = source_state(self.cwd)
        if now is None or now[0] != self.state:
            return
        p = _red_path(self.directory, self.key)
        p.parent.mkdir(parents=True, exist_ok=True)
        tmp = p.with_name(p.name + f".{os.getpid()}.tmp")
        tmp.write_text(json.dumps({
            "worktree": os.path.realpath(self.cwd), "argv": normalize(self.argv),
            "tree": self.state, "head": self.head, "exit": code, "ts": time.time(),
            "tail": _tail(self._segs), "run_s": run_s}), encoding="utf-8")
        os.replace(tmp, p)
        _prune(self.directory)
        self.red_stored = True

    def finish(self, code: int, *, narrowed: bool = False, interrupted: bool = False,
               run_s: float | None = None) -> None:
        """Remember a full success; forget the key on a failure. Never raises."""
        if self.key is None or interrupted or self.hit is not None:
            return
        try:
            if code != 0 or narrowed:
                _drop(self.directory, self.key)
                if self.store:
                    self.store_outcome = "store_skip_fail"
                    if (code != 0 and not narrowed and skip_known_red(self.environ)
                            and red_code(code)):
                        self._store_red(code, run_s)
                return
            if not self.store:
                return
            _drop(self.directory, self.key)  # a green run retires an older red of the key
            now = source_state(self.cwd)
            if now is None or now[0] != self.state:
                self.say("the source changed while the command ran: the result is not cached")
                return
            _store(self.directory, self.key, {
                "worktree": os.path.realpath(self.cwd), "argv": normalize(self.argv),
                "tree": self.state, "head": self.head, "exit": 0, "ts": time.time(),
                "tail": _tail(self._segs), "run_s": run_s})
            self.store_outcome = "store"
        except Exception as exc:
            self.say(f"bookkeeping failed ({type(exc).__name__}: {exc})")


def prepare(argv: list[str], directory: Path, cwd: str, environ=None, err=None, out=None) -> Plan:
    """Look the command up. Never raises; an inert plan (no key, no hit) on any problem."""
    err = err if err is not None else sys.stderr
    out = out if out is not None else sys.stdout
    plan = Plan(directory, cwd, argv, err, out)
    plan.environ = environ
    try:
        if disabled(environ) or not in_family(argv):
            return plan
        t0 = time.perf_counter()
        st = source_state(cwd)
        if st is None:
            return plan
        plan.state, plan.head = st
        if not cacheable(argv):
            plan.outcome = "uncacheable"
            return plan
        parts, notes, plan.fp_ms = toolchain_fp(argv, cwd, environ)
        for n in notes:
            plan.say(f"toolchain fingerprint: {n} (marker {UNKNOWN})")
        plan.key = _key(cwd, argv, plan.state, environ, parts)
        plan.key_ms = (time.perf_counter() - t0) * 1000.0 - plan.fp_ms
        plan.tap = plan._feed
        comps = {"src": plan.state, "toolchain": _digest(parts),
                 "env": _digest(env_part(environ))}
        try:
            if full_forced(environ, cwd):
                if not final_replayable(argv, parts):
                    plan.outcome = "skip_full"
                    return plan  # a filtered/unknown-toolchain final gate: run, store nothing
                plan.store = True  # its own full green is remembered like any other
                if not forced(environ):
                    plan.hit = _load(directory, plan.key)
                plan.outcome = ("skip_forced" if forced(environ)
                                else "hit_full" if plan.hit is not None else "miss_full")
                return plan
            plan.store = True
            if forced(environ):
                plan.outcome = "skip_forced"
                return plan
            if skip_known_red(environ):
                red = _load_red(directory, plan.key)
                if red is not None:  # same source state, same red: before failed-first narrowing
                    plan.hit, plan.outcome = red, "hit_red"
                    return plan
            if _failfirst_pending(directory, cwd, argv):
                plan.outcome = "skip_failfirst"
                return plan
            plan.hit = _load(directory, plan.key)
            plan.outcome = "hit" if plan.hit is not None else _classify_miss(
                directory, cwd, argv, comps)
        finally:
            try:
                _write_index(directory, cwd, argv, comps)
            except OSError:
                pass
    except Exception:
        plan.hit = None
    return plan


def _failfirst_pending(directory: Path, cwd: str, argv: list[str]) -> bool:
    """A failed-first record of this worktree+argv blocks a hit only while the worktree is still
    in the state the failure was recorded in (same HEAD, same dirty files with the same mtimes).
    A record left by another tree is stale: a green entry keyed by the current tree is proof on
    its own, and a red run of that tree has already dropped the key (Plan.finish)."""
    try:
        import heavy_failfirst  # type: ignore

        rec = heavy_failfirst.load(directory, cwd, argv)
        if rec is None:
            return False
        head, dirty = heavy_failfirst._snapshot(cwd)
        return rec.get("head") == head and (rec.get("dirty") or {}) == dirty
    except Exception:
        return False
