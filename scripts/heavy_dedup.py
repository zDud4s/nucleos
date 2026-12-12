#!/usr/bin/env python3
"""Deduplication of identical queued broker requests (spec 2026-12-06-broker-espera-agnostica, 3.7).

Pure and import-safe: no side effects at import, and nothing here is wired into `heavy.py` yet.
The broker uses it in three steps:

1. Identity. `identity_key(worktree, argv, tree_hash)` names a request: the worktree, the
   normalized argv and the hash of the worktree's content (`tree_hash(worktree)`: the git tree of
   what is on disk, dirty and untracked files included, so an edit changes it). `stamp(rec, ...)`
   adds the key to a queue record; the fields are additive (`dedup_key`, `dedup_shape`,
   `tree_hash`) and records without them simply never match.
2. Matching, over the queue records (`_entries(queue_dir)`: `(path, rec)` pairs, or bare records).
   `find_identical` returns the oldest still-queued entry with the same key: the new waiter attaches
   to it instead of queueing. `find_superseded` returns the oldest still-queued entry with the same
   worktree + argv but another tree hash: it is dropped and replaced by the new request. Neither
   ever returns an entry that is running (held, admitted, started) or already superseded.
3. Result sharing, file based, under `<broker state>/dedup/`. The entry id is the queue file name
   without its priority part (`<epoch_ns>-<pid>`), stable while aging changes the priority.
   `attach` records a waiter; the owner of the entry calls `publish_result` with its exit code when
   its run ends; a dropped entry gets `mark_superseded(old, new)`. `read_result` returns the record,
   following `superseded` to the replacement's result when there is one, and otherwise the explicit
   `superseded` outcome (exit `EXIT_SUPERSEDED`). `None` means still pending.
"""

from __future__ import annotations

import hashlib
import json
import os
import subprocess
import tempfile
import time
from pathlib import Path

KEY_VERSION = 1
DEDUP_DIR = "dedup"
OUTCOME_DONE = "done"
OUTCOME_SUPERSEDED = "superseded"
EXIT_SUPERSEDED = 76  # 75 is the queue timeout; a superseded waiter with no new result exits 76
MAX_FOLLOW = 8  # superseded -> replacement hops read_result follows before giving up
RESULT_TTL_S = 24 * 3600.0
# Queue records carrying any of these are past admission (or already replaced): never matched.
_NOT_QUEUED_KEYS = ("admitted", "started", "held", "running")


# ----------------------------------------------------------------------------- identity


def _prog(word: str) -> str:
    base = os.path.basename(str(word).replace("\\", "/")).lower()
    for ext in (".exe", ".cmd", ".bat", ".ps1"):
        if base.endswith(ext):
            return base[: -len(ext)]
    return base


def normalize_argv(argv) -> list[str]:
    """The program as its bare lower-case name (`C:/x/Cargo.EXE` -> `cargo`), the rest verbatim:
    word order and flags can change what runs, so they are kept as given."""
    argv = [str(a) for a in (argv or [])]
    return [_prog(argv[0])] + argv[1:] if argv else []


def normalize_worktree(worktree) -> str:
    """One spelling per directory: forward slashes, no trailing slash, case folded where the file
    system folds it (Windows)."""
    p = os.path.normcase(os.path.normpath(str(worktree)))
    return p.replace("\\", "/").rstrip("/") or "/"


def _digest(obj) -> str:
    return hashlib.sha256(json.dumps(obj, ensure_ascii=False, separators=(",", ":"))
                          .encode("utf-8")).hexdigest()


def shape_key(worktree, argv) -> str:
    """Worktree + normalized argv, without the tree hash: what supersession compares."""
    return _digest([KEY_VERSION, normalize_worktree(worktree), normalize_argv(argv)])


def identity_key(worktree, argv, tree_hash) -> str | None:
    """Worktree + normalized argv + tree hash. None when the hash is unknown: an unknown state can
    never be shown identical, so such a request is not deduplicated."""
    if not tree_hash:
        return None
    return _digest([KEY_VERSION, normalize_worktree(worktree), normalize_argv(argv), str(tree_hash)])


def _git(cwd: str, *args: str, env=None) -> bytes | None:
    try:
        out = subprocess.run(["git", "-c", "core.quotepath=off", *args], cwd=cwd, env=env,
                             capture_output=True, timeout=60)
    except (OSError, subprocess.SubprocessError):
        return None
    return out.stdout if out.returncode == 0 else None


def _fallback_tree_hash(top: str) -> str | None:
    """HEAD plus a digest of the dirty state (`git diff HEAD` and the untracked file list with
    their contents' sizes and mtimes), for when the index-copy route cannot run."""
    head = _git(top, "rev-parse", "HEAD")
    if head is None:
        return None
    diff = _git(top, "diff", "HEAD", "--binary")
    untracked = _git(top, "ls-files", "--others", "--exclude-standard", "-z")
    if diff is None or untracked is None:
        return None
    h = hashlib.sha256(head.strip())
    h.update(b"\0diff\0" + diff)
    for name in sorted(n for n in untracked.split(b"\0") if n):
        h.update(b"\0u\0" + name)
        try:
            st = os.stat(os.path.join(top, name.decode("utf-8", "replace")))
            h.update(f"{st.st_size}:{st.st_mtime_ns}".encode())
        except OSError:
            h.update(b"?")
    return "dirty:" + h.hexdigest()


def tree_hash(worktree, source_state=None) -> str | None:
    """Hash of the worktree's content as it is on disk, dirty and untracked state included, or
    None when git cannot say. Uses the result cache's `source_state` (git tree id of a copy of the
    worktree's index after `git add -A`) when importable; else HEAD + a digest of the dirty state.
    `source_state` replaces that function (tests)."""
    cwd = str(worktree)
    if source_state is None:
        try:
            from heavy_cache import source_state  # noqa: PLC0415 - optional, keeps import cheap
        except Exception:  # pragma: no cover - module missing or broken
            source_state = None
    if source_state is not None:
        try:
            st = source_state(cwd)
        except Exception:
            st = None
        if st and st[0]:
            return st[0]
    top = _git(cwd, "rev-parse", "--show-toplevel")
    if not top:
        return None
    return _fallback_tree_hash(top.decode("utf-8", "replace").strip())


def stamp(rec: dict, worktree, argv, tree_hash_value) -> dict:
    """The queue record with the dedup fields added (a copy; the input is left as it was)."""
    out = dict(rec)
    out["dedup_shape"] = shape_key(worktree, argv)
    out["tree_hash"] = tree_hash_value or None
    out["dedup_key"] = identity_key(worktree, argv, tree_hash_value)
    return out


# ----------------------------------------------------------------------------- matching


def _split(entry) -> tuple[Path | None, dict]:
    if isinstance(entry, tuple) and len(entry) == 2 and isinstance(entry[1], dict):
        path, rec = entry
        return (Path(path) if path is not None else None), rec
    if isinstance(entry, dict):
        return None, entry
    return None, {}


def entry_id(entry) -> str | None:
    """`<epoch_ns>-<pid>` of a queue entry: its file name without the priority part, which aging
    and the VIP lane change; from the record (`arrival_ns`, `pid`) when there is no path."""
    path, rec = _split(entry)
    if path is not None:
        parts = path.name.split("-")
        if len(parts) >= 3 and parts[1].isdigit():
            return f"{parts[1]}-{parts[2]}"
    if rec.get("arrival_ns") is not None and rec.get("pid") is not None:
        return f"{rec['arrival_ns']}-{rec['pid']}"
    return None


def _arrival(entry) -> int:
    eid = entry_id(entry)
    try:
        return int(eid.split("-")[0]) if eid else 0
    except ValueError:
        return 0


def is_queued(entry) -> bool:
    """Still waiting for admission: not running, not marked superseded."""
    _, rec = _split(entry)
    if not rec or rec.get("superseded"):
        return False
    return not any(rec.get(k) for k in _NOT_QUEUED_KEYS)


def _oldest(entries):
    best = None
    for e in entries:
        if best is None or _arrival(e) < _arrival(best):
            best = e
    return best


def find_identical(queue_entries, key):
    """Oldest still-queued entry whose `dedup_key` is `key`, or None (also when `key` is None)."""
    if not key:
        return None
    return _oldest(e for e in (queue_entries or [])
                   if is_queued(e) and _split(e)[1].get("dedup_key") == key)


def find_superseded(queue_entries, worktree, argv, new_tree_hash):
    """Oldest still-queued entry for the same worktree + argv whose tree hash is known and differs
    from `new_tree_hash`, or None. An unknown hash on either side never supersedes."""
    if not new_tree_hash:
        return None
    shape = shape_key(worktree, argv)
    return _oldest(e for e in (queue_entries or [])
                   if is_queued(e) and _split(e)[1].get("dedup_shape") == shape
                   and _split(e)[1].get("tree_hash")
                   and _split(e)[1].get("tree_hash") != new_tree_hash)


# ----------------------------------------------------------------------------- result sharing


def dedup_dir(directory) -> Path:
    return Path(directory) / DEDUP_DIR


def _result_path(directory, eid: str) -> Path:
    return dedup_dir(directory) / f"{eid}.json"


def _write_atomic(path: Path, obj: dict) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    fd, tmp = tempfile.mkstemp(prefix=path.name + ".", suffix=".tmp", dir=str(path.parent))
    try:
        with os.fdopen(fd, "w", encoding="utf-8") as f:
            json.dump(obj, f)
        for _ in range(25):  # Windows: a reader holding the target open refuses the replace
            try:
                os.replace(tmp, path)
                return
            except PermissionError:
                time.sleep(0.02)
        os.replace(tmp, path)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise


def attach(directory, eid: str, pid: int, ctime=None, now=None) -> Path:
    """Record that waiter `pid` waits on entry `eid`'s result. Returns the attachment file."""
    p = dedup_dir(directory) / f"{eid}.att" / str(pid)
    _write_atomic(p, {"pid": pid, "ctime": ctime, "entry": eid,
                      "ts": time.time() if now is None else now})
    return p


def attached(directory, eid: str) -> list[dict]:
    """Waiter records attached to entry `eid` (no liveness check; the caller has one)."""
    out = []
    try:
        files = sorted((dedup_dir(directory) / f"{eid}.att").iterdir())
    except OSError:
        return out
    for f in files:
        try:
            out.append(json.loads(f.read_text(encoding="utf-8")))
        except (OSError, ValueError):
            continue
    return out


def publish_result(directory, eid: str, exit_code: int, now=None, **extra) -> dict:
    """The run of entry `eid` ended with `exit_code`: what every attached waiter returns."""
    rec = dict(extra, entry=eid, outcome=OUTCOME_DONE, exit=int(exit_code),
               ts=time.time() if now is None else now)
    _write_atomic(_result_path(directory, eid), rec)
    return rec


def mark_superseded(directory, old_eid: str, new_eid: str | None, now=None) -> dict:
    """Entry `old_eid` was dropped from the queue in favour of `new_eid` (a changed tree)."""
    rec = {"entry": old_eid, "outcome": OUTCOME_SUPERSEDED, "by": new_eid,
           "exit": EXIT_SUPERSEDED, "ts": time.time() if now is None else now}
    _write_atomic(_result_path(directory, old_eid), rec)
    return rec


def _load(directory, eid: str) -> dict | None:
    try:
        rec = json.loads(_result_path(directory, eid).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return rec if isinstance(rec, dict) else None


def read_result(directory, eid: str, follow: bool = True) -> dict | None:
    """The outcome for a waiter of entry `eid`, or None while pending.

    `done`: `exit` is the run's exit code. `superseded`: with `follow`, the replacement's `done`
    result when there is one (with `via` listing the superseded ids); else the explicit
    `superseded` record, `exit` = EXIT_SUPERSEDED. A chain longer than MAX_FOLLOW, or a cycle,
    stops at the last superseded record."""
    rec = _load(directory, eid)
    if rec is None or not follow or rec.get("outcome") != OUTCOME_SUPERSEDED:
        return rec
    via, seen, cur = [eid], {eid}, rec
    for _ in range(MAX_FOLLOW):
        nxt = cur.get("by")
        if not nxt or nxt in seen:
            break
        nrec = _load(directory, nxt)
        if nrec is None:
            break
        if nrec.get("outcome") == OUTCOME_DONE:
            return dict(nrec, via=via)
        if nrec.get("outcome") != OUTCOME_SUPERSEDED:
            break
        via.append(nxt)
        seen.add(nxt)
        cur = nrec
    return cur


def prune(directory, ttl_s: float = RESULT_TTL_S, now=None) -> int:
    """Remove result records older than `ttl_s` (and their attachment dirs). Returns how many
    results went. Never raises."""
    now = time.time() if now is None else now
    gone = 0
    try:
        files = list(dedup_dir(directory).glob("*.json"))
    except OSError:
        return 0
    for f in files:
        rec = None
        try:
            rec = json.loads(f.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            pass
        ts = rec.get("ts") if isinstance(rec, dict) else None
        if not isinstance(ts, (int, float)) or now - ts <= ttl_s:
            continue
        try:
            f.unlink()
            gone += 1
        except OSError:
            continue
        att = f.with_suffix(".att")
        try:
            for a in att.iterdir():
                try:
                    a.unlink()
                except OSError:
                    pass
            att.rmdir()
        except OSError:
            pass
    return gone
