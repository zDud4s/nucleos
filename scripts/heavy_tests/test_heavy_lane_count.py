#!/usr/bin/env python3
"""Tests for the tree lane count (spec 2026-12-19-faixas-de-arvore-no-broker-design, D2/D5): the
pure `lane_count`, driven by the shared vectors core/tests/vectors/lanes.json, which the Rust
mirror (core/src/execution/lanes.rs) also reads.

    python -m pytest -q scripts/heavy_tests/test_heavy_lane_count.py
"""

from __future__ import annotations

import importlib.util
import json
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
VECTORS = ROOT / "core" / "tests" / "vectors" / "lanes.json"


def _load(name, rel):
    spec = importlib.util.spec_from_file_location(name, ROOT / rel)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


hc = _load("heavy_cost_lanes", "scripts/heavy_cost.py")


def _cases():
    return json.loads(VECTORS.read_text(encoding="utf-8"))["cases"]


class Vectors(unittest.TestCase):
    def test_every_case(self):
        for case in _cases():
            with self.subTest(case["name"]):
                got = hc.lane_count(case["capacity"], case["lane_weight"], case["vip_weight"],
                                    case["mode"], case["headroom"])
                self.assertEqual(list(got), case["expect"])
                if "active" in case:
                    self.assertEqual(hc.lane_admits(case["active"], got[0]), case["admits"])

    def test_vectors_cover_the_contract(self):
        names = " ".join(c["name"] for c in _cases())
        for word in ("fix_", "dyn_", "vip_subtracted", "small_free", "capacity_drop",
                     "invalid_mode", "headroom_"):
            self.assertIn(word, names)


class Unusable(unittest.TestCase):
    """Inputs the typed Rust mirror cannot receive, so no shared vector can carry them."""

    def test_never_raises_and_never_zero_lanes(self):
        self.assertEqual(hc.lane_count(None), (1, 1))
        self.assertEqual(hc.lane_count("4", 2, 0, "fixed"), (1, 1))
        self.assertEqual(hc.lane_count(4, "3", None, None), (2, 2))
        self.assertEqual(hc.lane_count(4, 1.5, True, "auto"), (2, 2))

    def test_defaults(self):
        self.assertEqual(hc.lane_count(6), (3, 2))


if __name__ == "__main__":
    unittest.main()
