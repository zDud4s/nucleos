#!/usr/bin/env python3
"""`go test` and `npx vitest`/`npx tsc` take the light lane while the token budget is full, even
with nothing learned in light.json; they count against their own cap; cargo still waits.

WHY: measured 2026-12-07, go ran median 1 s but waited p90 976 s and npx vitest/tsc ran p90 146 s
but waited p90 2161 s behind rust suites, while python steps (learned light) waited ~0. Shims
named `go`, `npx` and `cargo` stand in for the real tools, so nothing real runs. "Machine full" is
a live sleeper holding the whole capacity (see test_heavy_light_broker).

    python scripts/heavy_tests/test_heavy_go_npx_light_lane.py -v
"""

from __future__ import annotations

import json
import os
import stat
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from test_heavy_light_broker import PASS_ARGV, Base  # noqa: E402


class GoNpxLightLane(Base):
    def shim(self, name: str) -> str:
        d = Path(self.tmp) / "bin"
        d.mkdir(exist_ok=True)
        if os.name == "nt":
            p = d / f"{name}.cmd"
            p.write_text("@echo off\r\nexit /b 0\r\n", encoding="utf-8")
        else:
            p = d / name
            p.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            p.chmod(p.stat().st_mode | stat.S_IEXEC)
        return str(p)

    def tool_env(self, **extra: str) -> dict:
        # The verification cache would answer a repeated command without running it.
        return self.env(NUCLEOS_HEAVY_CACHE="0", NUCLEOS_HEAVY_TARGET="0", **extra)

    def tool_holder(self, pid: int) -> None:
        d = self.state / "light"
        d.mkdir(parents=True, exist_ok=True)
        (d / str(pid)).write_text(
            json.dumps({"pid": pid, "cls": "go|test|-|a|c", "tool": True}), encoding="utf-8")

    def assertLight(self, argv: list[str]) -> None:
        before = len(self.log_rows())
        cp = self.run_broker(argv, self.tool_env())
        self.assertEqual(cp.returncode, 0, cp.stdout + cp.stderr)
        rows = self.log_rows()
        self.assertEqual(len(rows), before + 1, rows)
        self.assertEqual(rows[-1].get("lane"), "light", rows[-1])
        self.assertEqual(rows[-1]["exit"], 0)

    def test_go_and_npx_admitted_while_full_without_learned_entry(self) -> None:
        holder = self.hold_full()
        go, npx = self.shim("go"), self.shim("npx")
        for argv in ([go, "test", "./..."], [go, "vet", "./..."], [npx, "vitest", "run"],
                     [npx, "tsc", "--noEmit"]):
            with self.subTest(argv=argv[1:]):
                self.assertLight(argv)
        # None of them took a token, and every lane record is gone.
        self.assertEqual(self.held_names(), [str(holder.pid)])
        self.assertEqual(list((self.state / "light").glob("*")), [])

    def test_learned_refusal_is_overridden_by_static_entry(self) -> None:
        # light.json measured go test as too big (the 2026-12-07 numbers): still admitted.
        self.hold_full()
        go = self.shim("go")
        argv = [go, "test", "./..."]
        self.write_light(argv=argv, n=20, mem_mb=2485.1, run_s=190.4, cores=0.49, light=False)
        self.assertLight(argv)

    def test_tool_cap_full_waits(self) -> None:
        self.hold_full()
        go, npx = self.shim("go"), self.shim("npx")
        a, b = self.sleeper(), self.sleeper()
        self.tool_holder(a.pid)
        self.tool_holder(b.pid)
        with self.subTest("go test"):
            self.assertWaits(self.run_broker([go, "test", "./..."], self.tool_env()))
        with self.subTest("npx vitest"):
            self.assertWaits(self.run_broker([npx, "vitest", "run"], self.tool_env()))
        with self.subTest("NUCLEOS_HEAVY_LIGHT_TOOL_MAX=1 with one live tool run"):
            (self.state / "light" / str(b.pid)).unlink()
            self.assertWaits(self.run_broker([npx, "tsc", "--noEmit"],
                                             self.tool_env(NUCLEOS_HEAVY_LIGHT_TOOL_MAX="1")))

    def test_tool_runs_leave_python_its_places(self) -> None:
        # Two tool runs fill the tool cap; a learned-light python step is still admitted.
        self.hold_full()
        a, b = self.sleeper(), self.sleeper()
        self.tool_holder(a.pid)
        self.tool_holder(b.pid)
        self.write_light()
        cp = self.run_broker(PASS_ARGV, self.env())
        self.assertEqual(cp.returncode, 0, cp.stdout + cp.stderr)
        self.assertEqual(self.log_rows()[-1].get("lane"), "light")

    def test_cargo_test_still_waits(self) -> None:
        self.hold_full()
        cargo = self.shim("cargo")
        self.assertWaits(self.run_broker([cargo, "test", "-p", "nucleos-core"],
                                         self.tool_env(), wait_max="1"))


if __name__ == "__main__":
    unittest.main()
