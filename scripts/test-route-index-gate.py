#!/usr/bin/env python3
"""Test of the route index freshness gate (scripts/route_index_gate.py).

Runs the gate's own synthetic cases and then the real check against this checkout, so a route in
the router with no index entry, or an entry whose route is gone, fails here. Exit 0 = green.
"""
import os
import subprocess
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
GATE = ROOT / "scripts" / "route_index_gate.py"
# Generous: the gate subprocess is slow under verification load. Override with ROUTE_GATE_TEST_TIMEOUT.
GATE_TIMEOUT_S = int(os.environ.get("ROUTE_GATE_TEST_TIMEOUT", "600"))


def run_gate(*args):
    return subprocess.run(
        [sys.executable, str(GATE), *args],
        cwd=ROOT, capture_output=True, text=True, timeout=GATE_TIMEOUT_S,
    )


class RouteIndexGate(unittest.TestCase):
    def test_self_test_cases_pass(self):
        r = run_gate("--self-test")
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        # Stale-route, missing-entry and doc-purpose cases must be among those that ran.
        for case in ("ok   s5", "ok   s6", "ok   s8", "ok   s9"):
            self.assertIn(case, r.stdout)

    def test_committed_index_is_fresh(self):
        r = run_gate()
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
        self.assertIn("route index fresh", r.stdout)

    def test_exemptions_are_stated(self):
        text = GATE.read_text(encoding="utf-8")
        for route in ('"/routes/search"', '"/runs/{id}/message"', '"/proposals/{id}/approve"'):
            self.assertIn(route, text)


if __name__ == "__main__":
    unittest.main()
