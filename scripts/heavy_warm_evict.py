"""Automatic eviction of per-worktree warm dirs (`<warm home>/warm/<project>/<wt-id>/`).

Layout (core/crates/nucleos-base/src/warm.rs): a dir holds `.worktree` and `.last_used` (epoch ms);
`<project>/shared/` is never touched. Two passes, both fail-open (an error never blocks a job):

  * `maybe_spawn_pass` (after a broker run, throttled): a detached process evicts dirs idle longer
    than the idle time, then LRU beyond the count cap and the total size cap.
  * `floor_pass` (before admitting a heavy job): when free space on the warm home's drive is under
    the floor, evicts every un-held dir not used in the last few minutes, LRU first, until above it.

A dir is never deleted while held: `<wt-id>/.held` names the daemon's PID (alive = held), or a live
broker record (cwd, argv, any string) or this process's env points into it. Eviction renames the dir
to `<wt-id>.evicting-<pid>`, re-checks, then deletes; leftovers are cleaned on later passes. Links
are never followed and nothing outside `<home>/warm/<project>/` is touched.

Config, file (`<state dir>/config.json`) > env > default: `warm_idle_s` / NUCLEOS_HEAVY_WARM_IDLE_S
(7200), `warm_max_dirs` / ..._MAX_DIRS (8), `warm_max_gb` / ..._MAX_GB (30), `warm_floor_gb` /
..._FLOOR_GB (40), `warm_min_age_s` / ..._MIN_AGE_S (300), `warm_throttle_s` / ..._THROTTLE_S (600).
`warm_evict: false` or NUCLEOS_HEAVY_WARM_EVICT=0 turns it off; under NUCLEOS_HEAVY_LOCAL (the
broker's tests) it is off unless NUCLEOS_HEAVY_WARM_EVICT=1. NUCLEOS_WARM_HOME (absolute) is the
only home scanned when set; else the dev home and ~/.nucleos. Each eviction is a line in
`<state dir>/warm-evict.log`."""

from __future__ import annotations

import json
import os
import re
import shutil
import stat
import subprocess
import sys
import time
from pathlib import Path

GB = 1024 ** 3
WT_ID = re.compile(r"^[0-9a-f]{16}$")
EVICTING = re.compile(r"^([0-9a-f]{16})\.evicting-(\d+)$")
STAMP = "warm-evict.stamp"
LOG = "warm-evict.log"
LOG_MAX = 1_000_000
HELD_GARBAGE_S = 86400.0
DEFAULTS = {"idle_s": 7200.0, "max_dirs": 8.0, "max_gb": 30.0, "floor_gb": 40.0,
            "min_age_s": 300.0, "throttle_s": 600.0}


def _num(v, default):
    if isinstance(v, bool):
        return default
    try:
        f = float(v)
    except (TypeError, ValueError):
        return default
    return f if f >= 0 else default


def load_config(state_dir) -> dict:
    """The effective settings: file > env > default; garbage falls through. `enabled` too."""
    try:
        data = json.loads((Path(state_dir) / "config.json").read_text(encoding="utf-8"))
        if not isinstance(data, dict):
            data = {}
    except Exception:
        data = {}
    cfg = {}
    for key, default in DEFAULTS.items():
        env = os.environ.get("NUCLEOS_HEAVY_WARM_" + key.upper())
        cfg[key] = _num(data.get("warm_" + key), _num(env, default))
    flag = os.environ.get("NUCLEOS_HEAVY_WARM_EVICT")
    # The broker's own tests (and a trial of a checkout's broker) run with NUCLEOS_HEAVY_LOCAL: they
    # must never evict this machine's real warm dirs, so there it is opt-in (NUCLEOS_HEAVY_WARM_EVICT=1).
    local_off = bool(os.environ.get("NUCLEOS_HEAVY_LOCAL")) and flag != "1"
    cfg["enabled"] = data.get("warm_evict") is not False and flag != "0" and not local_off
    return cfg


def homes(dev_home) -> list[Path]:
    """Warm homes to scan: NUCLEOS_WARM_HOME when absolute, else the dev home and ~/.nucleos."""
    env = os.environ.get("NUCLEOS_WARM_HOME")
    if env and os.path.isabs(env):
        return [Path(env)]
    out: list[Path] = []
    for h in (Path(dev_home), Path.home() / ".nucleos"):
        if h not in out:
            out.append(h)
    return out


def _is_link(path) -> bool:
    try:
        st = os.lstat(path)
    except OSError:
        return True
    if stat.S_ISLNK(st.st_mode):
        return True
    return bool(getattr(st, "st_file_attributes", 0) & getattr(stat, "FILE_ATTRIBUTE_REPARSE_POINT", 0x400))


def _real_dir(path) -> bool:
    return not _is_link(path) and os.path.isdir(path)


def tree_size(path) -> int:
    """Bytes under `path`, links counted but never followed."""
    total, stack = 0, [str(path)]
    while stack:
        cur = stack.pop()
        try:
            with os.scandir(cur) as it:
                for e in it:
                    try:
                        if _is_link(e.path):
                            continue
                        if e.is_dir(follow_symlinks=False):
                            stack.append(e.path)
                        else:
                            total += e.stat(follow_symlinks=False).st_size
                    except OSError:
                        pass
        except OSError:
            pass
    return total


def remove_tree(path) -> bool:
    """Delete `path` without following links (a link is unlinked itself). True when it is gone."""
    path = str(path)

    def unlink(p):
        try:
            os.unlink(p)
        except PermissionError:
            os.chmod(p, stat.S_IWRITE)
            os.unlink(p)

    def rmlink(p):
        try:
            os.rmdir(p)  # a Windows junction or directory symlink
        except OSError:
            unlink(p)

    def rec(d):
        with os.scandir(d) as it:
            entries = list(it)
        for e in entries:
            if _is_link(e.path):
                rmlink(e.path) if e.is_dir() else unlink(e.path)
            elif e.is_dir(follow_symlinks=False):
                rec(e.path)
            else:
                unlink(e.path)
        try:
            os.rmdir(d)
        except PermissionError:
            os.chmod(d, stat.S_IWRITE)
            os.rmdir(d)

    try:
        if _is_link(path):
            rmlink(path)
        else:
            rec(path)
    except OSError:
        pass
    return not os.path.lexists(path)


def _read_pid(path) -> int | None:
    try:
        return int(Path(path).read_text(encoding="utf-8").strip())
    except (OSError, ValueError):
        return None


def last_used_s(d) -> float:
    """Epoch seconds of the dir's last use: `.last_used` (ms), else the marker's mtime."""
    for name in (".last_used", ".worktree"):
        p = os.path.join(d, name)
        if not os.path.exists(p):
            continue
        if name == ".last_used":
            try:
                return int(Path(p).read_text(encoding="utf-8").strip()) / 1000.0
            except (OSError, ValueError):
                pass
        try:
            return os.stat(p).st_mtime
        except OSError:
            pass
    return time.time()  # unreadable markers: treat as just used


def is_held(d, alive, now) -> bool:
    """`<d>/.held` names a live PID. An unparseable file counts as held for a day."""
    p = os.path.join(d, ".held")
    if not os.path.lexists(p):
        return False
    pid = _read_pid(p)
    if pid is None:
        try:
            return now - os.stat(p).st_mtime < HELD_GARBAGE_S
        except OSError:
            return False
    try:
        return bool(alive(pid, None))
    except Exception:
        return True


def _strings(obj, out):
    if isinstance(obj, str):
        out.append(obj)
    elif isinstance(obj, dict):
        for v in obj.values():
            _strings(v, out)
    elif isinstance(obj, (list, tuple)):
        for v in obj:
            _strings(v, out)


def _norm(s: str) -> str:
    return s.replace("\\", "/").lower()


def broker_refs(state_dir, alive) -> list[str]:
    """Every string of the live held/queue broker records plus this process's cwd and env, normalized."""
    raw: list[str] = []
    for sub in ("held", "queue"):
        try:
            files = list((Path(state_dir) / sub).iterdir())
        except OSError:
            continue
        for f in files:
            try:
                rec = json.loads(f.read_text(encoding="utf-8"))
                if not alive(rec["pid"], rec.get("ctime")):
                    continue
            except Exception:
                continue
            _strings(rec, raw)
    try:
        raw.append(os.getcwd())
    except OSError:
        pass
    raw.extend(os.environ.values())
    return [_norm(s) for s in raw if s]


def referenced(d, refs) -> bool:
    key = _norm(str(d))
    return any(key in r for r in refs)


class Entry:
    def __init__(self, path: Path, home: Path):
        self.path, self.home = path, home
        self.used = last_used_s(path)


def scan(home) -> tuple[list[Entry], list[Path]]:
    """(live wt dirs, leftover `.evicting-*` dirs) under `<home>/warm/<project>/`."""
    entries, leftovers = [], []
    root = Path(home) / "warm"
    if not _real_dir(root):
        return entries, leftovers
    try:
        projects = [p for p in root.iterdir() if _real_dir(p)]
    except OSError:
        return entries, leftovers
    for proj in projects:
        try:
            kids = list(proj.iterdir())
        except OSError:
            continue
        for k in kids:
            if not _real_dir(k):
                continue
            if EVICTING.match(k.name):
                leftovers.append(k)
            elif WT_ID.match(k.name) and (
                    os.path.exists(k / ".last_used") or os.path.exists(k / ".worktree")):
                entries.append(Entry(k, Path(home)))
    return entries, leftovers


def _log(state_dir, path, reason, nbytes, log=None):
    line = json.dumps({"ts": int(time.time()), "path": str(path), "reason": reason, "bytes": nbytes})
    if log is not None:
        log(line)
        return
    try:
        f = Path(state_dir) / LOG
        f.parent.mkdir(parents=True, exist_ok=True)
        try:
            if f.stat().st_size > LOG_MAX:
                os.replace(f, f.with_name(LOG + ".1"))
        except OSError:
            pass
        with open(f, "a", encoding="utf-8") as fh:
            fh.write(line + "\n")
    except OSError:
        pass


def _evict(e: Entry, reason, state_dir, alive, refs_fn, now, log, size=None) -> int:
    """Rename, re-check, delete. Returns bytes freed (0 when skipped)."""
    tmp = e.path.with_name(f"{e.path.name}.evicting-{os.getpid()}")
    try:
        os.rename(e.path, tmp)  # fails while something has files open in it: in use
    except OSError:
        return 0
    if is_held(tmp, alive, now) or referenced(e.path, refs_fn()):
        try:
            os.rename(tmp, e.path)
        except OSError:
            pass
        return 0
    nbytes = size if size is not None else tree_size(tmp)
    if not remove_tree(tmp):
        _log(state_dir, e.path, reason + " (partial)", nbytes, log)
        return nbytes
    _log(state_dir, e.path, reason, nbytes, log)
    return nbytes


def _clean_leftovers(leftovers, alive):
    for d in leftovers:
        m = EVICTING.match(d.name)
        try:
            if m and int(m.group(2)) != os.getpid() and alive(int(m.group(2)), None):
                continue
        except Exception:
            continue
        remove_tree(d)


def run_pass(homes_, cfg, state_dir, *, alive, free_fn=None, now=None, floor=False, log=None) -> int:
    """One eviction pass over `homes_`. `floor` ignores idle/count/size caps and evicts by free space.
    Returns the number of dirs evicted. Never raises."""
    now = time.time() if now is None else now
    evicted = 0
    try:
        for home in homes_:
            entries, leftovers = scan(home)
            if not floor:
                _clean_leftovers(leftovers, alive)
            refs_fn = lambda: broker_refs(state_dir, alive)  # noqa: E731
            refs = refs_fn()
            entries.sort(key=lambda e: e.used)  # LRU first

            def free_ok():
                return floor and free_fn(_existing(home)) >= cfg["floor_gb"] * GB

            def busy(e):
                return is_held(e.path, alive, now) or referenced(e.path, refs)

            if floor:
                if free_ok():
                    continue
                for e in entries:
                    if now - e.used < cfg["min_age_s"] or busy(e):
                        continue
                    if _evict(e, "disk floor", state_dir, alive, refs_fn, now, log):
                        evicted += 1
                    if free_ok():
                        break
                continue
            keep = []
            for e in entries:
                if now - e.used > cfg["idle_s"] and not busy(e):
                    if _evict(e, "idle", state_dir, alive, refs_fn, now, log):
                        evicted += 1
                        continue
                keep.append(e)
            while len(keep) > cfg["max_dirs"]:
                victim = next((e for e in keep if not busy(e)), None)
                if victim is None:
                    break
                keep.remove(victim)
                if _evict(victim, "count cap", state_dir, alive, refs_fn, now, log):
                    evicted += 1
                else:
                    pass  # in use after all: it stays counted nowhere, the next pass retries
            sizes = {id(e): tree_size(e.path) for e in keep}
            total = sum(sizes.values())
            for e in list(keep):
                if total <= cfg["max_gb"] * GB:
                    break
                if busy(e):
                    continue
                if _evict(e, "size cap", state_dir, alive, refs_fn, now, log, sizes[id(e)]):
                    evicted += 1
                    total -= sizes[id(e)]
    except Exception:
        pass
    return evicted


def _existing(p: Path) -> Path:
    p = Path(p)
    while not p.exists() and p.parent != p:
        p = p.parent
    return p


def floor_pass(state_dir, dev_home, alive, free_fn=None, now=None, log=None) -> int:
    """Before admission: evict by free space when under the floor. Fail-open, returns evictions."""
    try:
        cfg = load_config(state_dir)
        if not cfg["enabled"]:
            return 0
        free_fn = free_fn or (lambda p: shutil.disk_usage(p).free)
        return run_pass(homes(dev_home), cfg, state_dir, alive=alive, free_fn=free_fn,
                        now=now, floor=True, log=log)
    except Exception:
        return 0


def maybe_spawn_pass(state_dir, dev_home, now=None, spawn=None) -> bool:
    """After a broker run: at most once per throttle, start a detached normal pass. True if started."""
    try:
        cfg = load_config(state_dir)
        if not cfg["enabled"]:
            return False
        stamp = Path(state_dir) / STAMP
        now = time.time() if now is None else now
        try:
            if now - stamp.stat().st_mtime < cfg["throttle_s"]:
                return False
        except OSError:
            pass
        stamp.parent.mkdir(parents=True, exist_ok=True)
        stamp.touch()
        (spawn or _spawn)(state_dir, dev_home)
        return True
    except Exception:
        return False


def _spawn(state_dir, dev_home):
    flags = 0
    if os.name == "nt":
        flags = 0x00000008 | 0x08000000 | 0x00000200  # DETACHED | NO_WINDOW | NEW_GROUP
    subprocess.Popen([sys.executable, str(Path(__file__).resolve()), str(state_dir), str(dev_home)],
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                     creationflags=flags, close_fds=True)


def main(argv) -> int:
    if len(argv) != 2:
        return 2
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    try:
        import heavy  # type: ignore

        alive = heavy.is_alive
    except Exception:
        return 0  # no liveness check, no deletion
    state_dir = argv[0]
    cfg = load_config(state_dir)
    if cfg["enabled"]:
        run_pass(homes(argv[1]), cfg, state_dir, alive=alive,
                 free_fn=lambda p: shutil.disk_usage(p).free)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
