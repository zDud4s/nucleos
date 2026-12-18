#!/usr/bin/env python3
"""`--test-threads` for the nextest steps of scripts/gates.sh.

The heavy broker admits up to `suite_cap` suites at once and nextest defaults to one thread per
logical CPU, so cap suites together start cap x CPUs test processes. This gives each suite its
share: cpus // cap, never below 2. An explicit NUCLEOS_GATE_TEST_THREADS or NEXTEST_TEST_THREADS wins.

CLI: prints the number (nothing, exit 0, when it cannot decide); gates.sh treats empty as "no flag".
"""

import os
import sys
from pathlib import Path

FLOOR = 2


def _positive(value):
    try:
        n = int(str(value).strip())
    except (TypeError, ValueError):
        return None
    return n if n > 0 else None


def threads(cpus, cap, env=None):
    env = os.environ if env is None else env
    for key in ("NUCLEOS_GATE_TEST_THREADS", "NEXTEST_TEST_THREADS"):
        n = _positive(env.get(key))
        if n:
            return n
    cpus = _positive(cpus) or FLOOR
    cap = _positive(cap) or 1  # 0 = cap off, junk: a suite may have the whole machine
    return max(FLOOR, cpus // cap)


def broker_cap():
    """The broker's suite cap, read-only; None when it cannot be resolved."""
    try:
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        import heavy_cost
        return heavy_cost.suite_cap()
    except Exception:
        return None


def main():
    try:
        print(threads(os.cpu_count(), broker_cap()))
    except Exception:
        pass
    return 0


if __name__ == "__main__":
    sys.exit(main())
