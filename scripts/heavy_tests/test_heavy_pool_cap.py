#!/usr/bin/env python3
"""Tests for `scripts/heavy_pool_cap.py`: the broker reads the pool cap and the cache env from
the daemon-written `<dev home>/resources/heavy_config.json`, fails open to the defaults, empties
unleased target slots over the caps (least recently used first) and never follows a link."""

from __future__ import annotations

import importlib.util
import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CAP = ROOT / "scripts" / "heavy_pool_cap.py"
HEAVY = ROOT / "scripts" / "heavy.py"

GB = 1 << 30


def load(path: Path, name: str):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def cfg(target_gb: float, slot_gb: float, relocate: bool = True, env: dict | None = None) -> dict:
    return {"version": 1, "pool": {"target_disk_gb": target_gb, "slot_cap_gb": slot_gb},
            "caches": {"relocate": relocate, "env": env or {}}}


def make_slot(td_root: Path, k: int, nbytes: int, age_s: float = 0.0) -> Path:
    slot = td_root / f".cargo-target-pool-{k}"
    (slot / "debug" / "deps").mkdir(parents=True, exist_ok=True)
    with open(slot / "debug" / "deps" / "blob.rlib", "wb") as f:
        f.write(b"\0" * nbytes)
    if age_s:
        t = time.time() - age_s
        os.utime(slot, (t, t))
    return slot


def make_dir_link(link: Path, target: Path) -> bool:
    """A directory symlink, else (Windows without the privilege) a junction. False when neither
    can be made here."""
    try:
        os.symlink(str(target), str(link), target_is_directory=True)
        return True
    except (OSError, NotImplementedError):
        pass
    if os.name == "nt":
        r = subprocess.run(["cmd", "/c", "mklink", "/J", str(link), str(target)],
                           capture_output=True)
        return r.returncode == 0
    return False


class PoolCapTests(unittest.TestCase):
    def setUp(self) -> None:
        self.cap = load(CAP, "heavy_pool_cap_under_test")
        self.tmp = Path(tempfile.mkdtemp(prefix="heavy-pool-cap-"))
        self.td = self.tmp / "td"
        self.td.mkdir()
        # Byte caps in these tests are tiny: one "GB" of the config is 1 KiB here.
        self._gb = self.cap.GB
        self.cap.GB = 1024

    def tearDown(self) -> None:
        self.cap.GB = self._gb
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_missing_or_corrupt_config_falls_back_to_defaults(self) -> None:
        home = self.tmp / "home"
        got = self.cap.load_config(home)
        self.assertEqual(got["pool"]["target_disk_gb"], self.cap.DEFAULT_TARGET_DISK_GB)
        self.assertEqual(got["pool"]["slot_cap_gb"], self.cap.DEFAULT_SLOT_CAP_GB)
        self.assertEqual(self.cap.DEFAULT_TARGET_DISK_GB, 60)
        self.assertEqual(self.cap.DEFAULT_SLOT_CAP_GB, 30)
        path = home / "resources" / "heavy_config.json"
        path.parent.mkdir(parents=True)
        path.write_text("{not json", encoding="utf-8")
        got = self.cap.load_config(home)
        self.assertEqual(got["pool"]["target_disk_gb"], 60)
        self.assertEqual(got["caches"]["env"], {})
        # A wrong type for one key falls back for that key only.
        path.write_text(json.dumps({"version": 1, "pool": {"target_disk_gb": "lots",
                                                           "slot_cap_gb": 12},
                                    "caches": {"relocate": True, "env": {"SCCACHE_DIR": "/c"}}}),
                        encoding="utf-8")
        got = self.cap.load_config(home)
        self.assertEqual(got["pool"]["target_disk_gb"], 60)
        self.assertEqual(got["pool"]["slot_cap_gb"], 12)
        self.assertEqual(got["caches"]["env"], {"SCCACHE_DIR": "/c"})

    def test_slot_over_cap_is_emptied_when_not_leased(self) -> None:
        big = make_slot(self.td, 1, 5 * 1024)
        small = make_slot(self.td, 2, 512)
        actions = self.cap.enforce(self.td, set(), cfg(100, 2))
        self.assertTrue(big.is_dir(), "the slot dir itself is kept")
        self.assertEqual(list(big.iterdir()), [])
        self.assertEqual(self.cap.slot_bytes(small), 512)
        self.assertEqual(len(actions), 1)
        self.assertIn(str(big), actions[0])

    def test_leased_slot_is_never_touched(self) -> None:
        big = make_slot(self.td, 1, 5 * 1024)
        other = make_slot(self.td, 2, 3 * 1024, age_s=3600)
        actions = self.cap.enforce(self.td, {1}, cfg(4, 2))
        self.assertEqual(self.cap.slot_bytes(big), 5 * 1024)
        # Over both caps, the global budget still frees the unleased one only.
        self.assertEqual(self.cap.slot_bytes(other), 0)
        self.assertTrue(all(str(big) not in a for a in actions))
        # A refused claim (a lease taken meanwhile) also counts as leased.
        make_slot(self.td, 2, 3 * 1024)
        actions = self.cap.enforce(self.td, set(), cfg(4, 2), claim=lambda k: False)
        self.assertEqual(actions, [])
        self.assertEqual(self.cap.slot_bytes(big), 5 * 1024)

    def test_global_budget_frees_lru_slots(self) -> None:
        old = make_slot(self.td, 1, 2 * 1024)
        mid = make_slot(self.td, 2, 2 * 1024)
        new = make_slot(self.td, 3, 2 * 1024)
        last_used = {1: 100.0, 2: 200.0, 3: 300.0}
        actions = self.cap.enforce(self.td, set(), cfg(4, 30), last_used=last_used)
        self.assertEqual(self.cap.slot_bytes(old), 0)
        self.assertEqual(self.cap.slot_bytes(mid), 2 * 1024)
        self.assertEqual(self.cap.slot_bytes(new), 2 * 1024)
        self.assertEqual(len(actions), 1)
        # Without timestamps the slot dir's mtime orders them.
        make_slot(self.td, 1, 2 * 1024)
        t = time.time()
        os.utime(self.td / ".cargo-target-pool-1", (t, t))
        os.utime(self.td / ".cargo-target-pool-2", (t - 50, t - 50))
        os.utime(self.td / ".cargo-target-pool-3", (t - 900, t - 900))
        self.cap.enforce(self.td, set(), cfg(4, 30))
        self.assertEqual(self.cap.slot_bytes(new), 0)
        self.assertEqual(self.cap.slot_bytes(old), 2 * 1024)

    def test_cache_env_skips_keys_already_set(self) -> None:
        c = cfg(60, 30, env={"SCCACHE_DIR": "/dev/caches/sccache", "GOFLAGS": "-modcacherw",
                             "npm_config_cache": "/dev/caches/npm"})
        got = self.cap.cache_env(c, {"GOFLAGS": "-mod=vendor", "PATH": "/bin"})
        self.assertEqual(got, {"SCCACHE_DIR": "/dev/caches/sccache",
                               "npm_config_cache": "/dev/caches/npm"})

    def test_opt_out_env_disables_cache_env(self) -> None:
        c = cfg(60, 30, env={"SCCACHE_DIR": "/dev/caches/sccache"})
        self.assertEqual(self.cap.cache_env(c, {"NUCLEOS_CACHES_RELOCATE": "0"}), {})
        off = cfg(60, 30, relocate=False, env={"SCCACHE_DIR": "/dev/caches/sccache"})
        self.assertEqual(self.cap.cache_env(off, {}), {})
        self.assertEqual(self.cap.cache_env(c, {}), {"SCCACHE_DIR": "/dev/caches/sccache"})

    def test_project_opt_out_reads_project_json(self) -> None:
        proj = self.tmp / "proj"
        wf = proj / ".nucleos" / "workflow"
        wf.mkdir(parents=True)
        (proj / "sub").mkdir()
        self.assertFalse(self.cap.project_opt_out(proj / "sub"))
        (wf / "project.json").write_text(
            json.dumps({"resources": {"caches": {"relocate": False}}}), encoding="utf-8")
        self.assertTrue(self.cap.project_opt_out(proj / "sub"))
        (wf / "project.json").write_text(
            json.dumps({"resources.caches.relocate": False}), encoding="utf-8")
        self.assertTrue(self.cap.project_opt_out(proj))
        (wf / "project.json").write_text("{bad", encoding="utf-8")
        self.assertFalse(self.cap.project_opt_out(proj))

    def test_enforce_never_follows_a_link(self) -> None:
        outside = self.tmp / "outside"
        (outside / "keep").mkdir(parents=True)
        precious = outside / "keep" / "precious.bin"
        precious.write_bytes(b"\1" * (8 * 1024))
        slot = make_slot(self.td, 1, 3 * 1024)
        if not make_dir_link(slot / "linked", outside):
            self.skipTest("no directory link can be made here")
        # The link's target is not counted in the slot.
        self.assertEqual(self.cap.slot_bytes(slot), 3 * 1024)
        self.cap.enforce(self.td, set(), cfg(100, 2))
        self.assertTrue(precious.is_file(), "the link's target survives")
        self.assertEqual(precious.stat().st_size, 8 * 1024)
        self.assertFalse(os.path.lexists(slot / "linked"), "the link itself goes")
        # A slot dir that is itself a link is never touched.
        alias = self.td / ".cargo-target-pool-2"
        self.assertTrue(make_dir_link(alias, outside))
        self.assertEqual(self.cap.slot_bytes(alias), 0)
        self.cap.enforce(self.td, set(), cfg(0, 0))
        self.assertTrue(precious.is_file())


class HeavyHooksTests(unittest.TestCase):
    """The two hooks in heavy.py: release_slot enforces the cap, run_child adds the cache env."""

    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="heavy-pool-hooks-"))
        self.saved = dict(os.environ)
        for k in list(os.environ):
            if k.startswith("NUCLEOS_HEAVY") or k == "NUCLEOS_CACHES_RELOCATE":
                os.environ.pop(k)
        self.state = self.tmp / "state"
        self.state.mkdir()
        self.home = self.tmp / "home"
        os.environ["NUCLEOS_HEAVY_DIR"] = str(self.state)
        os.environ["NUCLEOS_HEAVY_TD_ROOT"] = str(self.tmp / "td")
        os.environ["NUCLEOS_DEV_HOME"] = str(self.home)
        os.environ["NUCLEOS_HEAVY_POOL_CAP_EVERY_S"] = "0"
        self.heavy = load(HEAVY, "heavy_pool_hooks_under_test")

    def tearDown(self) -> None:
        os.environ.clear()
        os.environ.update(self.saved)
        shutil.rmtree(self.tmp, ignore_errors=True)

    def write_config(self, c: dict) -> None:
        path = self.home / "resources" / "heavy_config.json"
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(c), encoding="utf-8")

    def test_release_slot_enforces_the_cap_on_free_slots_only(self) -> None:
        h = self.heavy
        self.write_config(cfg(0.000001, 0.000001))
        mine = h.try_lease_slot(self.state, str(self.tmp / "wt-a"))
        self.assertIsNotNone(mine)
        k = mine[0]
        Path(mine[1]).mkdir(parents=True, exist_ok=True)
        (Path(mine[1]) / "a.bin").write_bytes(b"\0" * 4096)
        other = Path(h.slot_dir(k + 1))
        other.mkdir(parents=True)
        (other / "b.bin").write_bytes(b"\0" * 4096)
        # Slot k+1 is leased by a live process (this test's parent stands in for it).
        h._write_slot(self.state, k + 1, {"pid": os.getppid(), "worktree": "x",
                                          "last_worktree": "x", "acquired": time.time()})
        h.release_slot(self.state, mine)
        self.assertEqual(list(Path(mine[1]).iterdir()), [])
        self.assertTrue((other / "b.bin").is_file())

    def test_release_slot_skips_when_state_dir_is_not_the_td_roots(self) -> None:
        h = self.heavy
        os.environ.pop("NUCLEOS_HEAVY_TD_ROOT")
        os.environ["NUCLEOS_DEV_HOME"] = str(self.tmp / "td")
        self.write_config(cfg(0.000001, 0.000001))
        lease = h.try_lease_slot(self.state, str(self.tmp / "wt-a"))
        Path(lease[1]).mkdir(parents=True, exist_ok=True)
        (Path(lease[1]) / "a.bin").write_bytes(b"\0" * 4096)
        h.release_slot(self.state, lease)
        self.assertTrue((Path(lease[1]) / "a.bin").is_file())

    def test_run_child_adds_the_cache_env(self) -> None:
        h = self.heavy
        self.write_config(cfg(60, 30, env={"SCCACHE_DIR": str(self.tmp / "sc"),
                                           "GOFLAGS": "-modcacherw"}))
        out = self.tmp / "env.json"
        code = ("import json,os,sys; json.dump({k: os.environ.get(k) for k in "
                "('SCCACHE_DIR','GOFLAGS')}, open(sys.argv[1],'w'))")
        env = dict(os.environ, GOFLAGS="-mod=vendor")
        rc, _ = h.run_child([sys.executable, "-c", code, str(out)], env, None)
        self.assertEqual(rc, 0)
        got = json.loads(out.read_text(encoding="utf-8"))
        self.assertEqual(got, {"SCCACHE_DIR": str(self.tmp / "sc"), "GOFLAGS": "-mod=vendor"})


if __name__ == "__main__":
    unittest.main()
