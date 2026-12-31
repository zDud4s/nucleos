#!/usr/bin/env python3
"""Per-tree incremental target dir (`NUCLEOS_TREE_TARGET_DIR`, scripts/heavy.py).

The daemon sets the variable on a tree's gate units. Such a cargo run builds in that dir with
CARGO_INCREMENTAL=1 and an EMPTY rustc wrapper (sccache refuses incremental). Without it (pooled
ad-hoc builds, the integration postgate) the pool and sccache settings are as before. The disk
floor makes room for the dir, which is never a pool slot.

Fixtures (fake cargo, throwaway repo, hermetic state) come from test_heavy_targetdir.py.
"""

from __future__ import annotations

import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stderr
from pathlib import Path
from unittest import mock

HERE = Path(__file__).parent


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


base = _load("test_heavy_targetdir", HERE / "test_heavy_targetdir.py")
real = base.real

VAR = "NUCLEOS_TREE_TARGET_DIR"
BUILD_ENV = (VAR, "CARGO_INCREMENTAL", "RUSTC_WRAPPER", "CARGO_BUILD_RUSTC_WRAPPER")
# The fake cargo also records what decides incremental against sccache.
FAKE = base.FAKE.replace(
    '"argv": argv,\n    }))',
    '"argv": argv,\n'
    '        "inc": os.environ.get("CARGO_INCREMENTAL"),\n'
    '        "wrapper": os.environ.get("RUSTC_WRAPPER"),\n'
    '        "bwrapper": os.environ.get("CARGO_BUILD_RUSTC_WRAPPER"),\n'
    '    }))')


class TreeTargetRunTests(unittest.TestCase):
    # Borrowed, not inherited: a subclass would run every TargetDirTests test a second time.
    run_broker = base.TargetDirTests.run_broker
    log_rows = base.TargetDirTests.log_rows
    pool_index = base.TargetDirTests.pool_index

    def setUp(self) -> None:
        base.TargetDirTests.setUp(self)
        (self.tmp / "fake.py").write_text(FAKE, encoding="utf-8")
        self.tree = self.tmp / "tree-target" / "tree-1" / "wt-a"

    def env(self, **extra: str) -> dict:
        env = base.TargetDirTests.env(self)
        for k in BUILD_ENV:
            env.pop(k, None)
        env["NUCLEOS_HEAVY_MIN_FREE_GB"] = "0"  # admission is DiskTests' subject
        env.update(extra)
        return env

    def assert_tree_build(self, seen: dict) -> None:
        self.assertTrue(seen.get("td"), f"the child got no target dir: {seen}")
        self.assertEqual(real(seen["td"]), real(self.tree), seen)
        self.assertEqual(seen["inc"], "1", seen)
        self.assertEqual(seen["wrapper"], "", seen)
        self.assertEqual(seen["bwrapper"], "", seen)

    def test_gate_with_the_var_builds_incrementally_in_the_tree_dir(self) -> None:
        # What a tree gate inherits: a wrapper, incremental off and an outer CARGO_TARGET_DIR.
        rc, seen, _ = self.run_broker(**{
            VAR: str(self.tree),
            "RUSTC_WRAPPER": "keep-wrapper",
            "CARGO_INCREMENTAL": "0",
            "CARGO_TARGET_DIR": str(self.td_root / ".cargo-target-pool-1"),
        })
        self.assertEqual(rc, 0)
        self.assert_tree_build(seen)
        self.assertEqual(list(self.td_root.glob(".cargo-target-pool-*")), [])

    def test_nested_cargo_call_resolves_the_tree_dir(self) -> None:
        nested_out = self.tmp / "nested.json"
        cp = subprocess.run(
            [sys.executable, str(base.HEAVY), "hold-worktree", "--", sys.executable,
             str(self.tmp / "nested.py"), str(base.HEAVY), str(self.cargo), str(nested_out)],
            env=self.env(**{VAR: str(self.tree)}), cwd=str(self.repo),
            capture_output=True, text=True, timeout=120)
        self.assertEqual(cp.returncode, 0, cp.stderr)
        self.assert_tree_build(json.loads(nested_out.read_text(encoding="utf-8")))

    def test_without_the_var_the_pool_keeps_sccache(self) -> None:
        rc, seen, _ = self.run_broker(RUSTC_WRAPPER="keep-wrapper")
        self.assertEqual(rc, 0)
        self.pool_index(seen["td"])
        self.assertEqual(seen["inc"], "0", seen)
        self.assertEqual(seen["wrapper"], "keep-wrapper", seen)

    def test_without_the_var_the_postgate_dir_keeps_sccache(self) -> None:
        own = self.tmp / "postgate-td"
        rc, seen, _ = self.run_broker(RUSTC_WRAPPER="keep-wrapper", CARGO_TARGET_DIR=str(own))
        self.assertEqual(rc, 0)
        self.assertEqual(real(seen["td"]), real(own), seen)
        self.assertEqual(seen["inc"], "0", seen)
        self.assertEqual(seen["wrapper"], "keep-wrapper", seen)

    def test_a_target_dir_flag_of_its_own_is_left_alone(self) -> None:
        own = self.tmp / "own-td"
        rc, seen, _ = self.run_broker(
            ["test", "-p", "nucleos-core", "--target-dir", str(own)], **{VAR: str(self.tree)})
        self.assertEqual(rc, 0)
        self.assertEqual(real(seen["td"]), real(own), seen)
        self.assertEqual(seen["inc"], "0", seen)


class DiskTests(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        t = Path(tmp.name)
        self.root = t / "td"
        self.state = t / "state"
        self.tree = t / "tree-target" / "tree-1" / "wt-a"
        self.root.mkdir()
        (self.state / "target-slots").mkdir(parents=True)
        env = mock.patch.dict(os.environ, {
            "NUCLEOS_HEAVY_TD_ROOT": str(self.root), "NUCLEOS_HEAVY_TARGET_SLOTS": "2",
            "NUCLEOS_HEAVY_MIN_FREE_GB": "20", VAR: str(self.tree)})
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop("NUCLEOS_HEAVY_TARGET", None)
        scripts = str(HERE.parent)
        sys.path.insert(0, scripts)
        self.addCleanup(sys.path.remove, scripts)
        self.heavy = _load("heavy_tree_under_test", HERE.parent / "heavy.py")
        self.disk = _load("heavy_disk_tree_under_test", HERE.parent / "heavy_disk.py")

    def admit(self, free: float) -> str | None:
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_FAKE_FREE_GB": str(free)}):
            return self.heavy.disk_floor_check(["cargo", "test"], str(self.root.parent))

    def test_a_cold_tree_dir_needs_its_footprint_above_the_floor(self) -> None:
        self.assertIsNotNone(self.admit(25))
        self.assertIsNone(self.admit(30))

    def test_a_built_tree_dir_needs_the_floor_only(self) -> None:
        (self.tree / "debug").mkdir(parents=True)
        self.assertIsNone(self.admit(25))
        self.assertIsNotNone(self.admit(19))

    def test_without_the_var_the_floor_is_unchanged(self) -> None:
        os.environ.pop(VAR)
        self.assertIsNone(self.admit(25))

    def test_reclaim_makes_the_headroom_and_never_touches_a_tree_dir(self) -> None:
        pool = self.root / ".cargo-target-pool-1" / "debug" / "incremental"
        tree = self.root / "tree-target" / "tree-1" / "wt-a" / "debug" / "incremental"
        for d in (pool, tree):
            d.mkdir(parents=True)
            (d / "f.bin").write_bytes(b"1")

        def free(_root) -> float:
            return 10.0 if pool.exists() else 20.0

        def run(headroom):
            with redirect_stderr(io.StringIO()):
                self.disk.ensure_floor(self.state, None, vars(self.heavy), free, 5,
                                       headroom_gb=headroom)

        run(None)  # no lease and no headroom: not a run that reclaims
        self.assertTrue(pool.exists())
        run(9.9)
        self.assertFalse(pool.exists())
        run(1000)  # short of the floor whatever is removed: still only pool slots go
        self.assertTrue((tree / "f.bin").exists())


if __name__ == "__main__":
    unittest.main()
