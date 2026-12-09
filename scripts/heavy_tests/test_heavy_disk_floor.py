#!/usr/bin/env python3
"""Tests for the free-disk preflight (#680) and for broker state surviving a full disk.

    python -m pytest -q scripts/heavy_tests/test_heavy_disk_floor.py
"""

from __future__ import annotations

import importlib.util
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
HEAVY = ROOT / "scripts" / "heavy.py"
spec = importlib.util.spec_from_file_location("heavy_floor_under_test", HEAVY)
heavy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(heavy)

CARGO = ["cargo", "build", "-p", "x"]


def _env(**kw):
    e = {k: v for k, v in os.environ.items()
         if k not in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET_DIR")}
    e.update(kw)
    return mock.patch.dict(os.environ, e, clear=True)


class DiskFloorCheckTest(unittest.TestCase):
    def test_below_floor_refuses_with_one_line_naming_floor_and_variable(self):
        with tempfile.TemporaryDirectory() as td, _env(
                NUCLEOS_HEAVY_MIN_FREE_GB="20", NUCLEOS_HEAVY_FAKE_FREE_GB="3.5",
                CARGO_TARGET_DIR=td):
            msg = heavy.disk_floor_check(CARGO)
        self.assertIsNotNone(msg)
        self.assertEqual(msg.count("\n"), 0)
        for part in ("3.5 GB", "20 GB", "NUCLEOS_HEAVY_MIN_FREE_GB"):
            self.assertIn(part, msg)

    def test_at_or_above_floor_passes(self):
        with tempfile.TemporaryDirectory() as td, _env(
                NUCLEOS_HEAVY_MIN_FREE_GB="20", NUCLEOS_HEAVY_FAKE_FREE_GB="20",
                CARGO_TARGET_DIR=td):
            self.assertIsNone(heavy.disk_floor_check(CARGO))

    def test_zero_switches_it_off(self):
        with _env(NUCLEOS_HEAVY_MIN_FREE_GB="0", NUCLEOS_HEAVY_FAKE_FREE_GB="0.1"):
            self.assertIsNone(heavy.disk_floor_check(CARGO))

    def test_default_floor_is_twenty_gb(self):
        with tempfile.TemporaryDirectory() as td, _env(
                NUCLEOS_HEAVY_FAKE_FREE_GB="15", CARGO_TARGET_DIR=td):
            os.environ.pop("NUCLEOS_HEAVY_MIN_FREE_GB", None)
            self.assertIn("20 GB", heavy.disk_floor_check(CARGO))

    def test_non_building_commands_are_not_checked(self):
        with _env(NUCLEOS_HEAVY_MIN_FREE_GB="20", NUCLEOS_HEAVY_FAKE_FREE_GB="1"):
            self.assertIsNone(heavy.disk_floor_check(["cargo", "fmt", "-p", "x"]))
            self.assertIsNone(heavy.disk_floor_check(["python", "x.py"]))

    def test_measures_the_drive_of_the_target_dir_flag(self):
        seen = []
        real = heavy.shutil.disk_usage

        def spy(p):
            seen.append(Path(p))
            return real(p)

        with tempfile.TemporaryDirectory() as td, _env(NUCLEOS_HEAVY_MIN_FREE_GB="1"), \
                mock.patch.object(heavy.shutil, "disk_usage", spy):
            heavy.disk_floor_check(CARGO + ["--target-dir", str(Path(td) / "not" / "yet")])
        self.assertTrue(seen and seen[0].resolve() == Path(td).resolve())

    def test_unmeasurable_drive_fails_open(self):
        with tempfile.TemporaryDirectory() as td, _env(
                NUCLEOS_HEAVY_MIN_FREE_GB="20", CARGO_TARGET_DIR=td), \
                mock.patch.object(heavy.shutil, "disk_usage", side_effect=OSError("x")):
            self.assertIsNone(heavy.disk_floor_check(CARGO))

    def test_broker_exits_nonzero_without_spawning(self):
        with tempfile.TemporaryDirectory() as td:
            e = dict(os.environ, NUCLEOS_HEAVY_DIR=td, NUCLEOS_HEAVY_MIN_FREE_GB="20",
                     NUCLEOS_HEAVY_FAKE_FREE_GB="2", CARGO_TARGET_DIR=td)
            r = subprocess.run([sys.executable, str(HEAVY), "cargo", "build"], env=e,
                               capture_output=True, text=True, timeout=60)
        self.assertEqual(r.returncode, heavy.EXIT_QUEUE_TIMEOUT)
        self.assertIn("NUCLEOS_HEAVY_MIN_FREE_GB", r.stderr)
        self.assertNotIn("Compiling", r.stdout + r.stderr)


class FullDiskStateTest(unittest.TestCase):
    def test_append_log_swallows_enospc(self):
        with tempfile.TemporaryDirectory() as td, \
                mock.patch.object(heavy.os, "open", side_effect=OSError(28, "No space")), \
                mock.patch.object(heavy, "_append_whole_nt", return_value=False):
            heavy.append_log({"exit": 3}, Path(td))  # must not raise

    def test_owner_write_failure_leaves_a_mutex_that_is_recovered(self):
        real_write = Path.write_text

        def enospc(path, *a, **kw):
            if path.name == "owner":
                raise OSError(28, "No space left on device")
            return real_write(path, *a, **kw)

        with tempfile.TemporaryDirectory() as td:
            m = heavy.Mutex(Path(td), timeout=5)
            with mock.patch.object(Path, "write_text", enospc):
                m.acquire()  # the failed owner record is not fatal
            self.assertTrue((Path(td) / ".mutex").is_dir())
            m.release()  # and the release removes the ownerless dir
            self.assertFalse((Path(td) / ".mutex").exists())

    def test_abandoned_ownerless_mutex_is_stale_after_five_seconds(self):
        with tempfile.TemporaryDirectory() as td:
            (Path(td) / ".mutex").mkdir()  # creator died between mkdir and the owner write
            m = heavy.Mutex(Path(td), timeout=5)
            self.assertFalse(m._stale())  # fresh: its creator may still be writing
            old = time.time() - 60
            os.utime(Path(td) / ".mutex", (old, old))
            self.assertTrue(m._stale())
            m.acquire()
            self.assertTrue(m.held)
            m.release()


if __name__ == "__main__":
    unittest.main()
