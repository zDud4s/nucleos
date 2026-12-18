#!/usr/bin/env python3
"""The effective slot count is visible (status, every log row) and cannot silently go stale.

2026-11-27: pools 3-4 sat idle for weeks although the default is 4 - a stale
NUCLEOS_HEAVY_TARGET_SLOTS inherited by the daemon (and so by every gate it spawns) won.
"""

from __future__ import annotations

import contextlib
import io
import json
import os
import re
import shutil
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent))
from test_heavy_timeout_log import load_heavy  # noqa: E402

SCRIPTS = Path(__file__).resolve().parents[1]


def _rows(directory: Path) -> list[dict]:
    text = (directory / "log.jsonl").read_text(encoding="utf-8")
    return [json.loads(l) for l in text.splitlines() if l.strip()]


class SlotsVisibilityTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.mkdtemp(prefix="heavy-slotsvis-")
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.state = Path(self.tmp) / "state"
        env = {"NUCLEOS_HEAVY_DIR": str(self.state)}
        p = mock.patch.dict(os.environ, env)
        p.start()
        self.addCleanup(p.stop)
        os.environ.pop("NUCLEOS_HEAVY_TARGET_SLOTS", None)

    def status_text(self, heavy) -> str:
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            heavy.main(["status"])
        return buf.getvalue()

    # (1) the daemon launcher must not carry a stale slot count into its children
    def test_run_daemon_drops_an_inherited_slot_count(self) -> None:
        text = (SCRIPTS / "run-daemon.ps1").read_text(encoding="utf-8")
        self.assertRegex(text, r"Remove-Item\s+Env:NUCLEOS_HEAVY_TARGET_SLOTS")

    # (2) status names the effective count and where it came from
    def test_status_says_default_source(self) -> None:
        heavy = load_heavy()
        out = self.status_text(heavy)
        # The default is derived from the machine (heavy_cost.derived_target_slots), not a fixed 4.
        self.assertRegex(out, r"target slots: \d+ \(source: derived\)")

    def test_default_slots_follow_pool_disk(self) -> None:
        heavy = load_heavy()
        for pct, want in (("50", 6), ("90", 5)):
            with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_FAKE_DISK_PCT": pct}):
                os.environ.pop("NUCLEOS_HEAVY_TARGET_SLOTS", None)
                self.assertEqual(heavy.target_slots_fixed(), want, pct)

    def test_status_says_env_source(self) -> None:
        heavy = load_heavy()
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_TARGET_SLOTS": "2"}):
            out = self.status_text(heavy)
        self.assertRegex(out, r"target slots: 2 \(source: env NUCLEOS_HEAVY_TARGET_SLOTS=2\)")

    def test_source_helper(self) -> None:
        heavy = load_heavy()
        self.assertEqual(heavy.target_slots_source(), "derived")
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_TARGET_SLOTS": "3"}):
            self.assertEqual(heavy.target_slots_source(), "env NUCLEOS_HEAVY_TARGET_SLOTS=3")

    # (3) every row records the slot count
    def test_every_row_records_slots(self) -> None:
        heavy = load_heavy()
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_TARGET_SLOTS": "3"}):
            heavy._log_timeout(self.state, "a", 1, "node", 1, 0.5, ["x"])
            heavy.append_log({"v": 1, "exit": 0}, self.state)
        for row in _rows(self.state):
            self.assertEqual(row["slots"], 3, row)

    # (4) slot wait and token wait are separate fields; wait_token_s stays the total
    def test_log_timeout_splits_the_slot_wait(self) -> None:
        heavy = load_heavy()
        heavy._log_timeout(self.state, "a", 1, "node", 1, 0.0, ["x"], waited_on="slot",
                           wait_token=10.0, wait_slot=7.0)
        row = _rows(self.state)[0]
        self.assertEqual(row["wait_token_s"], 10.0)
        self.assertEqual(row["wait_slot_s"], 7.0)
        self.assertEqual(row["wait_queue_s"], 3.0)

    def test_log_timeout_without_slot_wait_is_all_queue(self) -> None:
        heavy = load_heavy()
        heavy._log_timeout(self.state, "a", 1, "node", 1, 0.0, ["x"], waited_on="token",
                           wait_token=4.0)
        row = _rows(self.state)[0]
        self.assertEqual(row["wait_slot_s"], 0.0)
        self.assertEqual(row["wait_queue_s"], 4.0)

    def test_split_helper_never_goes_negative(self) -> None:
        heavy = load_heavy()
        self.assertEqual(heavy._wait_split(1.0, 2.0), {"wait_token_s": 1.0, "wait_slot_s": 1.0,
                                                       "wait_queue_s": 0.0})


if __name__ == "__main__":
    unittest.main()
