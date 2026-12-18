#!/usr/bin/env python3
"""Leaf self-check A/B: the four pre-registered criteria and the q30/q31 + heavy log re-run (S2).

The judge lives in `tree_autonomy_rate.py self-check-ab` (the four criteria, the gate review of
q30 = mean slot wait and q31 = red rate, and the verdict). This entry point runs it, so the 7-day
re-run is one command (default window 7 days):

Usage: python scripts/leaf_selfcheck_ab.py [--log PATH] [--db PATH] [--days N | --since ISO]
"""
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import tree_autonomy_rate  # noqa: E402

if __name__ == "__main__":
    sys.exit(tree_autonomy_rate.self_check_ab_main(sys.argv[1:]))
