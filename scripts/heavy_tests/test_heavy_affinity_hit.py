#!/usr/bin/env python3
"""The affinity_hit metric is decided from the leased slot's previous owner, so a run that took
the worktree lock (which wipes `cand`) still records a hit when it got its own slot back."""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent


class AffinityHitTest(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location("heavy_affinity_under_test", SCRIPTS / "heavy.py")
        cls.heavy = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.heavy)

    def test_previous_slot_is_a_hit(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertTrue(self.heavy._lease_affinity_hit((2, Path(d), d), d))

    def test_other_worktree_slot_is_a_miss(self):
        with tempfile.TemporaryDirectory() as a, tempfile.TemporaryDirectory() as b:
            self.assertFalse(self.heavy._lease_affinity_hit((2, Path(a), a), b))

    def test_no_lease_or_no_previous_owner_is_a_miss(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertFalse(self.heavy._lease_affinity_hit(None, d))
            self.assertFalse(self.heavy._lease_affinity_hit((1, Path(d), None), d))


if __name__ == "__main__":
    unittest.main()
