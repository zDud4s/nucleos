#!/usr/bin/env python3
"""Seed a cold gate target dir with registry-crate state from a warm sibling.

Every verify gate builds in `~/.nucleos/warm/<project>/<worktree_id>/target`, a directory that is new
for every worktree, so ~290 registry dependencies (build scripts and proc-macros included, which
sccache never caches) recompiled each time. Their fingerprints and artifacts do not depend on the
workspace path, so they can be taken from a recent sibling. Workspace crates never are: they rebuild
in a new checkout anyway and their fingerprints are path-keyed.

Absolute paths: a build script's `output` and `root-output` name the donor's target dir (link-search
paths, generated-file paths). Those two files are rewritten to the new target dir while copying.

Fails open: any error leaves the target dir as it was and the exit code 0. One line on stderr.

Usage: gate_seed.py <target_dir> [kind[,kind...]]   (kinds: check, build, test; default check)
Donors: warm siblings and the heavy.py pool dirs (NUCLEOS_HEAVY_TD_ROOT / NUCLEOS_DEV_HOME). One that
holds the wanted kind's artifacts wins over a more recent one that does not. Among equal coverage the
master checkout's warm dir wins over a more recent sibling (its deps follow master's Cargo.lock, which
most worktrees share); otherwise the most recent candidate wins.
Env:   NUCLEOS_GATE_SEED=0 disables. The master preference is flag gates.seed_target_from_master
       (default on; NUCLEOS_GATES_SEED_TARGET_FROM_MASTER=0 off).
"""
import hashlib
import os
import re
import shutil
import subprocess
import sys
import time

WORKSPACE_PREFIXES = ("nucleos",)  # packages, binaries and `nucleos_*` / `libnucleos_*` artifacts
BUSY_AGE = 30.0  # `.fingerprint` touched more recently than this: a build is writing it
MAX_AGE = 3 * 86400.0
LOCK_STALE = 1800.0
MIN_FREE_GB = 10.0  # heavy.py has no disk-floor constant of its own; below this, no seeding
REWRITE_NAMES = ("output", "root-output")
KINDS = ("check", "build", "test")


def is_workspace(stem):
    if stem.startswith("lib") and stem[3:].startswith(WORKSPACE_PREFIXES):
        stem = stem[3:]
    return stem.startswith(WORKSPACE_PREFIXES)


def newest_mtime(path):
    newest = 0.0
    stack = [path]
    while stack:
        cur = stack.pop()
        try:
            with os.scandir(cur) as it:
                for e in it:
                    if e.is_dir(follow_symlinks=False):
                        stack.append(e.path)
                    else:
                        newest = max(newest, e.stat(follow_symlinks=False).st_mtime)
        except OSError:
            continue
    return newest


def lock_held(donor):
    """True when `<donor>/debug/.cargo-lock` is held by a cargo, or when we cannot tell (doubt
    counts as busy). A donor without a lock file has never run cargo to completion: not held."""
    path = os.path.join(donor, "debug", ".cargo-lock")
    if not os.path.exists(path):
        return False
    try:
        with open(path, "r+b") as f:
            if os.name == "nt":
                import msvcrt
                try:
                    msvcrt.locking(f.fileno(), msvcrt.LK_NBLCK, 1)
                except OSError:
                    return True
                f.seek(0)
                msvcrt.locking(f.fileno(), msvcrt.LK_UNLCK, 1)
            else:
                import fcntl
                try:
                    fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                except OSError:
                    return True
                fcntl.flock(f.fileno(), fcntl.LOCK_UN)
        return False
    except Exception:
        return True


def donor_kinds(donor):
    """Which kinds of build the donor's registry artifacts serve. `check` (check and clippy) needs
    metadata-only deps: a `deps/lib*.rmeta` with no `.rlib` of the same stem. `build` (and `test`,
    whose registry deps are built the same way) needs a `deps/lib*.rlib`."""
    kinds = set()
    try:
        names = set(os.listdir(os.path.join(donor, "debug", "deps")))
    except OSError:
        return kinds
    for n in names:
        if not n.startswith("lib") or is_workspace(n):
            continue
        if n.endswith(".rlib"):
            kinds.update(("build", "test"))
        elif n.endswith(".rmeta") and n[:-5] + ".rlib" not in names:
            kinds.add("check")
    return kinds


def pool_dirs(env):
    """The heavy.py pool target dirs `<root>/.cargo-target-pool-<k>` (`debug/` directly inside)."""
    root = env.get("NUCLEOS_HEAVY_TD_ROOT") or env.get("NUCLEOS_DEV_HOME")
    if not root:
        if os.name == "nt":
            root = (env.get("SystemDrive") or "C:") + "\\nucleos-dev"
        else:
            xdg = env.get("XDG_DATA_HOME")
            root = os.path.join(xdg or os.path.expanduser("~/.local/share"), "nucleos-dev")
    try:
        return [os.path.join(root, n) for n in sorted(os.listdir(root)) if n.startswith(".cargo-target-pool-")]
    except OSError:
        return []


def seed_from_master(env):
    """Flag `gates.seed_target_from_master` (default on): `NUCLEOS_GATES_SEED_TARGET_FROM_MASTER=0`
    turns the master preference off."""
    return env.get("NUCLEOS_GATES_SEED_TARGET_FROM_MASTER") != "0"


def warm_id(worktree):
    """The warm dir name of a worktree path, as `nucleos-base/src/warm.rs::worktree_id` computes it:
    first 16 hex of sha256 of the lexical, lowercased path ('/'-separated, no `//?/`, no trailing '/')."""
    text = worktree.replace("\\", "/")
    if text.startswith("//?/"):
        text = text[4:]
    text = text.rstrip("/")
    return hashlib.sha256(text.lower().encode("utf-8")).hexdigest()[:16]


def master_worktree(porcelain):
    """From `git worktree list --porcelain`: the worktree whose branch is master (or main), else the
    main worktree (always the first entry). None when the text names no worktree."""
    entries = []
    for line in porcelain.splitlines():
        if line.startswith("worktree "):
            entries.append({"path": line[len("worktree "):].strip()})
        elif line.startswith("branch ") and entries:
            entries[-1]["branch"] = line[len("branch "):].strip()
    for ref in ("refs/heads/master", "refs/heads/main"):
        for e in entries:
            if e.get("branch") == ref:
                return e["path"]
    return entries[0]["path"] if entries else None


def master_target(target_dir, cwd=None):
    """The master checkout's warm target dir `<warm>/<warm_id(master)>/<target name>`, or None.

    One `git worktree list --porcelain` in cwd (gates.sh runs inside the worktree it verifies). Any
    failure answers None, and the caller falls back to the most recent sibling. Only computes a path:
    whether that dir exists, is fresh and holds the wanted artifacts is find_donor's check."""
    try:
        out = subprocess.run(["git", "worktree", "list", "--porcelain"], cwd=cwd, capture_output=True,
                             text=True, timeout=10)
        path = master_worktree(out.stdout) if out.returncode == 0 else None
    except Exception:
        return None
    if not path:
        return None
    own = os.path.abspath(target_dir)
    return os.path.join(os.path.dirname(os.path.dirname(own)), warm_id(path), os.path.basename(own))


def find_donor(target_dir, now, kinds=("check",), env=os.environ, with_reason=False, master=None):
    """Best donor among the warm siblings `<warm>/*/<target name>` and the heavy.py pool dirs.

    A candidate must have a `.fingerprint`, be at most MAX_AGE old, and not be busy (`.fingerprint`
    touched within BUSY_AGE, or `.cargo-lock` held). Candidates are ranked by how many of the wanted
    `kinds` their artifacts cover, then `master` (the master checkout's warm target dir, see
    master_target) before any other, then by recency; a candidate covering none is not used, because
    a nextest-only donor has no rmeta-only deps and would leave a clippy build cold."""
    own = os.path.abspath(target_dir)
    leaf = os.path.basename(own)
    warm = os.path.dirname(os.path.dirname(own))
    cands = []
    try:
        cands += [os.path.join(warm, n, leaf) for n in os.listdir(warm)]
    except OSError:
        pass
    cands += pool_dirs(env)
    master = os.path.normcase(os.path.abspath(master)) if master and seed_from_master(env) else None
    ranked, busy, uncovered = [], 0, 0
    for cand in cands:
        fp = os.path.join(cand, "debug", ".fingerprint")
        if os.path.abspath(cand) == own or not os.path.isdir(fp):
            continue
        age = now - newest_mtime(fp)
        if age >= MAX_AGE:
            continue
        if age < BUSY_AGE or lock_held(cand):
            busy += 1
            continue
        cover = len(set(kinds) & donor_kinds(cand))
        if cover == 0:
            uncovered += 1
            continue
        not_master = os.path.normcase(os.path.abspath(cand)) != master
        ranked.append((-cover, not_master, age, cand))
    ranked.sort()
    best = ranked[0][-1] if ranked else None
    if with_reason:
        return best, f"{busy} busy, {uncovered} without {'/'.join(kinds)} artifacts"
    return best


def _rewrite(src, dst, old_forms, new):
    with open(src, "rb") as f:
        text = f.read().decode("utf-8", "surrogateescape")
    for old in old_forms:
        text = text.replace(old, new)
    with open(dst, "wb") as f:
        f.write(text.encode("utf-8", "surrogateescape"))
    st = os.stat(src)
    os.utime(dst, ns=(st.st_atime_ns, st.st_mtime_ns))


def _link_or_copy(s, t, stats):
    try:
        os.link(s, t)
        stats[0] += 1
    except OSError:
        shutil.copy2(s, t)
        stats[1] += os.path.getsize(t)


def _seed_tree(src, dst, old_forms, new, stats, link):
    """Mirror src into dst. `output`/`root-output` are rewritten copies; fingerprint JSON is copied
    (small, and cargo rewrites it in place); everything else is hardlinked when `link`."""
    os.makedirs(dst)
    for cur, dirs, files in os.walk(src):
        rel = os.path.relpath(cur, src)
        out = dst if rel == "." else os.path.join(dst, rel)
        for d in dirs:
            os.makedirs(os.path.join(out, d), exist_ok=True)
        for f in files:
            s, t = os.path.join(cur, f), os.path.join(out, f)
            if f in REWRITE_NAMES:
                _rewrite(s, t, old_forms, new)
                stats[1] += os.path.getsize(t)
            elif link:
                _link_or_copy(s, t, stats)
            else:
                shutil.copy2(s, t)
                stats[1] += os.path.getsize(t)


def seed_from(donor, target_dir, stats=None):
    """Seed target_dir/debug from donor/debug. Returns the entry count.

    `stats` is [linked files, copied bytes], filled in for the caller's log line. Hashed registry
    artifacts in `deps/*` are hardlinked (cargo replaces them, never writes into them); `build/*`
    (~100 MB, build scripts may rewrite out/ in place) and the `.fingerprint` JSON are copied."""
    stats = stats if stats is not None else [0, 0]
    src, tmp = os.path.join(donor, "debug"), os.path.join(target_dir, "debug.seeding")
    new = os.path.abspath(target_dir)
    old = os.path.abspath(donor)
    # Longest first so a form that contains another is not half-replaced.
    old_forms = sorted({old, old.replace("\\", "/"), old.replace("/", "\\")}, key=len, reverse=True)
    if os.path.exists(tmp):
        shutil.rmtree(tmp)
    n = 0
    for sub in (".fingerprint", "build"):
        base = os.path.join(src, sub)
        if not os.path.isdir(base):
            continue
        os.makedirs(os.path.join(tmp, sub))
        for e in os.listdir(base):
            if is_workspace(e):
                continue
            s = os.path.join(base, e)
            if os.path.isdir(s):
                # build/* is copied, never linked: a rerun build script may fs::write into its
                # out/ files in place, which would change the donor's copy through a hardlink.
                _seed_tree(s, os.path.join(tmp, sub, e), old_forms, new, stats, link=False)
            else:
                shutil.copy2(s, os.path.join(tmp, sub, e))
                stats[1] += os.path.getsize(s)
            n += 1
    deps = os.path.join(src, "deps")
    if os.path.isdir(deps):
        os.makedirs(os.path.join(tmp, "deps"))
        for e in os.listdir(deps):
            s = os.path.join(deps, e)
            if is_workspace(e) or not os.path.isfile(s):
                continue
            _link_or_copy(s, os.path.join(tmp, "deps", e), stats)
            n += 1
    info = os.path.join(donor, ".rustc_info.json")
    if os.path.isfile(info) and not os.path.exists(os.path.join(target_dir, ".rustc_info.json")):
        shutil.copy2(info, os.path.join(target_dir, ".rustc_info.json"))
    os.rename(tmp, os.path.join(target_dir, "debug"))
    return n


def native_path(path, windows=(os.name == "nt")):
    """Turn a Git Bash path (/c/Users/...) into C:/Users/... on Windows.

    Python's abspath would otherwise read it as C:\\c\\Users\\..., find no
    donor, and silently skip the seed."""
    m = re.match(r"^/([A-Za-z])(/.*)?$", path)
    if windows and m:
        return m.group(1).upper() + ":" + (m.group(2) or "/")
    return path


def main(argv, env=os.environ, now=None):
    if len(argv) not in (2, 3):
        print("usage: gate_seed.py <target_dir> [kind[,kind...]]", file=sys.stderr)
        return 0
    kinds = tuple(k for k in (argv[2].split(",") if len(argv) == 3 else ["check"]) if k in KINDS) or ("check",)
    target = native_path(argv[1])
    if env.get("NUCLEOS_GATE_SEED") == "0":
        return 0
    if os.path.exists(os.path.join(target, "debug")):
        return 0
    started = time.time()
    now = started if now is None else now
    lock = os.path.join(os.path.dirname(os.path.abspath(target)), "." + os.path.basename(target) + ".seed.lock")
    try:
        try:
            os.makedirs(os.path.dirname(lock), exist_ok=True)
            os.mkdir(lock)
        except FileExistsError:
            try:
                stale = time.time() - os.stat(lock).st_mtime > LOCK_STALE
            except OSError:
                stale = False
            if not stale:
                print("gates: seed skipped, another gate is seeding this dir", file=sys.stderr)
                return 0
            os.utime(lock)
        try:
            if os.path.exists(os.path.join(target, "debug")):
                return 0
            donor, why = find_donor(target, now, kinds, env, with_reason=True, master=master_target(target))
            if donor is None:
                print(f"gates: seed skipped, no warm donor for kind={'/'.join(kinds)} ({why})", file=sys.stderr)
                return 0
            os.makedirs(target, exist_ok=True)
            free = shutil.disk_usage(target).free / 1e9
            if free < MIN_FREE_GB:
                print(f"gates: seed skipped, {free:.1f} GB free is below {MIN_FREE_GB:.0f} GB", file=sys.stderr)
                return 0
            stats = [0, 0]
            n = seed_from(donor, target, stats)
            print(f"gates: seeded {n} entries from {donor} (kind={'/'.join(kinds)}, linked={stats[0]}, "
                  f"copied={stats[1] / 1e6:.0f} MB)", file=sys.stderr)
        finally:
            try:
                os.rmdir(lock)
            except OSError:
                pass
    except Exception as exc:  # fail open
        print(f"gates: seed skipped ({exc})", file=sys.stderr)
        shutil.rmtree(os.path.join(target, "debug.seeding"), ignore_errors=True)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
