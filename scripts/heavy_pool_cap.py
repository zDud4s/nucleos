"""The heavy broker's pool cap and cache env, read from the daemon-written config.

The daemon writes `<dev home>/resources/heavy_config.json` (resource manager F0, task T17):

    {"version": 1,
     "pool": {"target_disk_gb": 60, "slot_cap_gb": 30},
     "caches": {"relocate": true, "env": {"SCCACHE_DIR": "...", ...}}}

Every read fails open: a missing, unreadable or malformed file (or a malformed key) gives the
defaults for what it could not read. `enforce` frees target slots (`.cargo-target-pool-<k>`)
over the caps; a leased slot is never touched and a link (symlink or junction) is never
followed: the link itself is removed, never what it points at."""

from __future__ import annotations

import json
import os
import stat
from pathlib import Path
from typing import Callable

DEFAULT_TARGET_DISK_GB = 60
DEFAULT_SLOT_CAP_GB = 30
CONFIG_FILE = Path("resources") / "heavy_config.json"
SLOT_PREFIX = ".cargo-target-pool-"
GB = 1 << 30

_REPARSE_POINT = 0x400  # FILE_ATTRIBUTE_REPARSE_POINT: symlinks and junctions on Windows


def _defaults() -> dict:
    return {"version": 1,
            "pool": {"target_disk_gb": DEFAULT_TARGET_DISK_GB,
                     "slot_cap_gb": DEFAULT_SLOT_CAP_GB},
            "caches": {"relocate": True, "env": {}}}


def _number(value, default):
    if isinstance(value, bool) or not isinstance(value, (int, float)) or value < 0:
        return default
    return value


def load_config(dev_home: Path) -> dict:
    """The config under `dev_home`, key by key over the defaults; any error gives the default."""
    cfg = _defaults()
    try:
        raw = json.loads((Path(dev_home) / CONFIG_FILE).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return cfg
    if not isinstance(raw, dict):
        return cfg
    pool = raw.get("pool")
    if isinstance(pool, dict):
        for key in ("target_disk_gb", "slot_cap_gb"):
            cfg["pool"][key] = _number(pool.get(key), cfg["pool"][key])
    caches = raw.get("caches")
    if isinstance(caches, dict):
        if isinstance(caches.get("relocate"), bool):
            cfg["caches"]["relocate"] = caches["relocate"]
        env = caches.get("env")
        if isinstance(env, dict):
            cfg["caches"]["env"] = {k: v for k, v in env.items()
                                    if isinstance(k, str) and isinstance(v, str)}
    return cfg


def _is_link(path) -> bool:
    """A symlink or a junction (any reparse point on Windows), judged without following it."""
    try:
        st = os.lstat(path)
    except OSError:
        return False
    if stat.S_ISLNK(st.st_mode):
        return True
    return bool(getattr(st, "st_file_attributes", 0) & _REPARSE_POINT)


def slot_bytes(slot_dir: Path) -> int:
    """The size of the files under `slot_dir`. Links are not followed and count nothing; a slot
    dir that is itself a link counts nothing."""
    if _is_link(slot_dir):
        return 0
    total = 0
    stack = [str(slot_dir)]
    while stack:
        try:
            entries = list(os.scandir(stack.pop()))
        except OSError:
            continue
        for entry in entries:
            if _is_link(entry.path):
                continue
            try:
                if entry.is_dir(follow_symlinks=False):
                    stack.append(entry.path)
                else:
                    total += entry.stat(follow_symlinks=False).st_size
            except OSError:
                continue
    return total


def _remove_link(path: str) -> None:
    try:
        os.unlink(path)
    except OSError:
        os.rmdir(path)  # a directory symlink or junction on Windows


def _remove_tree(path: str) -> None:
    """Delete a directory tree bottom-up; every link met is unlinked, never entered."""
    for entry in list(os.scandir(path)):
        try:
            if _is_link(entry.path):
                _remove_link(entry.path)
            elif entry.is_dir(follow_symlinks=False):
                _remove_tree(entry.path)
            else:
                _unlink_file(entry.path)
        except OSError:
            continue  # best effort: what is left is freed next time
    os.rmdir(path)


def _unlink_file(path: str) -> None:
    try:
        os.unlink(path)
    except PermissionError:
        os.chmod(path, stat.S_IWRITE)  # a read-only file on Windows
        os.unlink(path)


def _empty(slot: Path) -> None:
    """Delete the contents of the slot dir and keep the dir (a `cargo clean` equivalent)."""
    for entry in list(os.scandir(slot)):
        try:
            if _is_link(entry.path):
                _remove_link(entry.path)
            elif entry.is_dir(follow_symlinks=False):
                _remove_tree(entry.path)
            else:
                _unlink_file(entry.path)
        except OSError:
            continue


def slot_dirs(td_root: Path) -> dict[int, Path]:
    """The pool's slot dirs under `td_root`, by slot number."""
    found: dict[int, Path] = {}
    try:
        entries = list(os.scandir(td_root))
    except OSError:
        return found
    for entry in entries:
        name = entry.name
        if name.startswith(SLOT_PREFIX) and name[len(SLOT_PREFIX):].isdigit():
            found[int(name[len(SLOT_PREFIX):])] = Path(entry.path)
    return found


def enforce(td_root: Path, leased: set[int], cfg: dict,
            last_used: dict[int, float] | None = None,
            claim: Callable[[int], bool] | None = None,
            unclaim: Callable[[int], None] | None = None) -> list[str]:
    """Free unleased slots over the caps; returns one line per slot emptied.

    A slot above `slot_cap_gb` is emptied; then, while the slots together exceed
    `target_disk_gb`, unleased slots are emptied least recently used first (`last_used[k]`,
    else the slot dir's mtime). Slots in `leased` and slot dirs that are links are never
    touched. `claim(k)`, when given, is asked right before a slot is emptied and a False answer
    counts the slot as leased (it was leased meanwhile); `unclaim(k)` follows every emptying."""
    pool = cfg.get("pool") or {}
    slot_cap = _number(pool.get("slot_cap_gb"), DEFAULT_SLOT_CAP_GB) * GB
    budget = _number(pool.get("target_disk_gb"), DEFAULT_TARGET_DISK_GB) * GB
    slots = {k: p for k, p in slot_dirs(td_root).items() if not _is_link(p)}
    sizes = {k: slot_bytes(p) for k, p in slots.items()}
    actions: list[str] = []
    taken = set(leased)

    def free(k: int, why: str) -> None:
        if k in taken or sizes[k] == 0:
            return
        if claim is not None and not claim(k):
            taken.add(k)
            return
        try:
            before = sizes[k]
            _empty(slots[k])
            sizes[k] = slot_bytes(slots[k])
            actions.append(f"emptied {slots[k]} ({why}; {before} -> {sizes[k]} bytes)")
        finally:
            if unclaim is not None:
                unclaim(k)

    for k in sorted(slots):
        if sizes[k] > slot_cap:
            free(k, "over the slot cap")

    def age(k: int) -> float:
        if last_used and k in last_used:
            return float(last_used[k])
        try:
            return slots[k].stat().st_mtime
        except OSError:
            return 0.0

    for k in sorted(slots, key=lambda k: (age(k), k)):
        if sum(sizes.values()) <= budget:
            break
        free(k, "over the pool budget")
    return actions


def _off(value) -> bool:
    return str(value).strip().lower() in ("0", "false", "off", "no")


def cache_env(cfg: dict, environ: dict) -> dict:
    """The config's cache env minus the keys `environ` already has; {} when relocation is off
    in the config or `environ` says NUCLEOS_CACHES_RELOCATE=0."""
    caches = cfg.get("caches") or {}
    if caches.get("relocate") is False or _off(environ.get("NUCLEOS_CACHES_RELOCATE", "")):
        return {}
    env = caches.get("env") or {}
    return {k: v for k, v in env.items() if k not in environ}


def project_opt_out(start: Path) -> bool:
    """The project around `start` set `resources.caches.relocate` to false in its
    `.nucleos/workflow/project.json` (nested or as a dotted key). Any error: not opted out."""
    try:
        here = Path(start).resolve()
    except OSError:
        return False
    for d in (here, *here.parents):
        path = d / ".nucleos" / "workflow" / "project.json"
        if not path.is_file():
            continue
        try:
            raw = json.loads(path.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            return False
        if not isinstance(raw, dict):
            return False
        if raw.get("resources.caches.relocate") is False:
            return True
        res = raw.get("resources")
        caches = res.get("caches") if isinstance(res, dict) else None
        return isinstance(caches, dict) and caches.get("relocate") is False
    return False
