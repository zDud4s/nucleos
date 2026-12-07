#!/usr/bin/env python3
"""`cargo fmt` takes the light lane while the token budget is full; other cargo does not.

WHY: fmt needs no target dir and runs ~5 s, yet it queued behind suites and leaf agents timed out
on the token (26 of 54 exit-75s). A shim named `cargo` stands in for the real one, so nothing is
formatted. "Machine full" is a live sleeper holding the whole capacity (see test_heavy_light_broker).

    python scripts/heavy_tests/test_heavy_fmt_light_lane.py -v
"""

from __future__ import annotations

import os
import stat
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from test_heavy_light_broker import Base  # noqa: E402


class FmtLightLane(Base):
    def shim(self) -> str:
        d = Path(self.tmp) / "bin"
        d.mkdir(exist_ok=True)
        if os.name == "nt":
            p = d / "cargo.cmd"
            p.write_text("@echo off\r\nexit /b 0\r\n", encoding="utf-8")
        else:
            p = d / "cargo"
            p.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            p.chmod(p.stat().st_mode | stat.S_IEXEC)
        return str(p)

    def test_fmt_takes_light_lane_without_slot(self) -> None:
        self.hold_full()
        r = self.run_broker([self.shim(), "fmt", "-p", "nucleos-core"], self.env())
        self.assertEqual(r.returncode, 0, r.stderr)
        slots = self.state / "target-slots"
        self.assertEqual(list(slots.glob("*.json")) if slots.exists() else [], [],
                         "fmt must not lease a target-dir slot")

    def test_fmt_leaves_no_token_record(self) -> None:
        holder = self.hold_full()
        self.run_broker([self.shim(), "fmt", "-p", "nucleos-core"], self.env())
        self.assertEqual(self.held_names(), [str(holder.pid)])

    def test_test_still_waits(self) -> None:
        self.hold_full()
        r = self.run_broker([self.shim(), "test", "-p", "nucleos-core"], self.env(),
                            wait_max="1")
        self.assertEqual(r.returncode, 75, r.stderr)


if __name__ == "__main__":
    unittest.main()
