#!/usr/bin/env python3
"""Tests for the broker sweep of stale leftovers (`scripts/heavy.py`): `*.tmp` files in the
state root and target-slots/, and failfirst/ and td/ records past the retention. State lives
in a temp dir."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import os
import shutil
import tempfile
import time
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("heavy_sweep_stale", ROOT / "scripts" / "heavy.py")
heavy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(heavy)


def plant(path: Path, age_s: float = 0.0) -> Path:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text("{}", encoding="utf-8")
    if age_s:
        t = time.time() - age_s
        os.utime(path, (t, t))
    return path


class SweepStaleTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.mkdtemp(prefix="heavy-sweep-stale-")
        self.addCleanup(shutil.rmtree, self.tmp, ignore_errors=True)
        self.state = Path(self.tmp) / "state"
        self.state.mkdir()
        self.old_tmp = heavy.TMP_STALE_S + 60
        self.old_rec = heavy.RECORD_RETENTION_S + 60

    def test_old_tmp_goes_and_fresh_tmp_stays_in_root_and_target_slots(self):
        old_root = plant(self.state / "disk.json.1.tmp", self.old_tmp)
        new_root = plant(self.state / "disk.json.2.tmp")
        old_slot = plant(self.state / "target-slots" / "1.json.3.tmp", self.old_tmp)
        new_slot = plant(self.state / "target-slots" / "1.json.4.tmp")
        keep = plant(self.state / "target-slots" / "1.json", self.old_tmp)
        counts = heavy.sweep(self.state)
        self.assertFalse(old_root.exists())
        self.assertFalse(old_slot.exists())
        self.assertTrue(new_root.exists())
        self.assertTrue(new_slot.exists())
        self.assertTrue(keep.exists())
        self.assertEqual(counts["tmp"], 2)

    def test_old_failfirst_and_td_records_go_and_fresh_ones_stay(self):
        old_ff = plant(self.state / "failfirst" / "a.json", self.old_rec)
        new_ff = plant(self.state / "failfirst" / "b.json", heavy.RECORD_RETENTION_S - 3600)
        old_td = plant(self.state / "td" / "c.json", self.old_rec)
        new_td = plant(self.state / "td" / "d.json")
        counts = heavy.sweep(self.state)
        self.assertFalse(old_ff.exists())
        self.assertFalse(old_td.exists())
        self.assertTrue(new_ff.exists())
        self.assertTrue(new_td.exists())
        self.assertEqual(counts["records"], 2)

    def test_status_counts_the_leftovers_without_removing_them(self):
        old_tmp = plant(self.state / "disk.json.1.tmp", self.old_tmp)
        old_rec = plant(self.state / "td" / "c.json", self.old_rec)
        saved = os.environ.get("NUCLEOS_HEAVY_DIR")
        os.environ["NUCLEOS_HEAVY_DIR"] = str(self.state)
        self.addCleanup(lambda: os.environ.pop("NUCLEOS_HEAVY_DIR", None) if saved is None
                        else os.environ.__setitem__("NUCLEOS_HEAVY_DIR", saved))
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            heavy.cmd_status()
        self.assertIn("stale: 1 tmp, 1 records", out.getvalue())
        self.assertTrue(old_tmp.exists() and old_rec.exists())


if __name__ == "__main__":
    unittest.main()
