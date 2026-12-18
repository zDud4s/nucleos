#!/usr/bin/env python3
"""scripts/gate_threads.py: cpus and suite cap -> nextest --test-threads."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from gate_threads import threads  # noqa: E402


class GateThreads(unittest.TestCase):
    def test_share_of_cpus(self):
        self.assertEqual(threads(24, 3, {}), 8)
        self.assertEqual(threads(16, 4, {}), 4)

    def test_floor_is_two(self):
        self.assertEqual(threads(4, 3, {}), 2)
        self.assertEqual(threads(1, 3, {}), 2)
        self.assertEqual(threads(None, 3, {}), 2)

    def test_cap_off_or_junk_means_all_cpus(self):
        self.assertEqual(threads(12, 0, {}), 12)
        self.assertEqual(threads(12, None, {}), 12)

    def test_env_wins(self):
        self.assertEqual(threads(24, 3, {"NUCLEOS_GATE_TEST_THREADS": "5"}), 5)
        self.assertEqual(threads(24, 3, {"NEXTEST_TEST_THREADS": "1"}), 1)
        both = {"NUCLEOS_GATE_TEST_THREADS": "6", "NEXTEST_TEST_THREADS": "1"}
        self.assertEqual(threads(24, 3, both), 6)
        self.assertEqual(threads(24, 3, {"NUCLEOS_GATE_TEST_THREADS": "x"}), 8)


if __name__ == "__main__":
    unittest.main()
