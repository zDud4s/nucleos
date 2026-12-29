#!/usr/bin/env python3
"""Cover G9 in `scripts/gates.sh`: `test_wiring` folded into the full test run (one build).

Sources the real gates.sh (it returns before its gate groups when sourced), replaces `run` with a
function that only prints the label and the command, and calls `gate_core_tests`. Nothing compiles.
`NUCLEOS_GATE_WIRING_INLINE` unset or on: a single `core: test` step, no `core: invariants`.
Off (`0`/`false`): the old pre-step is back, first, filtered to `test_wiring::`.

Under a POSIX bash (Git's on Windows, never WSL's); `GIT_BASH` overrides the search.

Run:  python scripts/tests/test_gates_wiring_inline.py
"""

import importlib.util
import os
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
_spec = importlib.util.spec_from_file_location("gates_summary", SCRIPTS / "test-gates-summary.py")
_summary = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_summary)  # only defines helpers; its tests run under __main__ only

BASH, GATES = _summary.BASH, _summary.GATES

SCRIPT = r"""
source "$1"
run() { local label="$1"; shift 2; echo "STEP|$label|$*"; }
gate_args=(--target-dir /t); gate_pkgs=(-p nucleos-core -p nucleos-daemon); gate_tt=()
gate_core_tests "$2"
"""


def steps(kind: str, **env) -> list[tuple[str, str]]:
    base = {k: v for k, v in os.environ.items() if not k.startswith("NUCLEOS_GATE_")}
    with tempfile.TemporaryDirectory() as work:
        done = subprocess.run(
            [BASH, "-c", SCRIPT, "t", GATES.as_posix(), kind],
            cwd=work,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            env=dict(base, NUCLEOS_DEV_HOME=work, **env),
            timeout=120,
        )
    out = done.stdout.decode("utf-8", errors="replace").replace("\r\n", "\n")
    assert done.returncode == 0, out
    return [tuple(line.split("|", 2)[1:]) for line in out.splitlines() if line.startswith("STEP|")]


class WiringInline(unittest.TestCase):
    def test_default_is_one_nextest_step(self):
        got = steps("nextest")
        self.assertEqual([label for label, _ in got], ["core: test"])
        self.assertNotIn("test_wiring", got[0][1])
        self.assertIn("-p nucleos-daemon", got[0][1])

    def test_off_restores_the_pre_step_first(self):
        for off in ("0", "false"):
            got = steps("nextest", NUCLEOS_GATE_WIRING_INLINE=off)
            self.assertEqual([label for label, _ in got], ["core: invariants", "core: test"])
            self.assertIn("test(/^test_wiring::/)", got[0][1])
            self.assertIn("--max-fail=1", got[0][1])
            self.assertNotIn("test_wiring", got[1][1])

    def test_libtest_path(self):
        self.assertEqual([l for l, _ in steps("libtest")], ["core: test"])
        got = steps("libtest", NUCLEOS_GATE_WIRING_INLINE="0")
        self.assertEqual([l for l, _ in got], ["core: invariants", "core: test"])
        self.assertIn("test_wiring::", got[0][1])
        self.assertTrue(got[1][1].startswith("cargo test"))

    def test_no_fail_fast_still_applies(self):
        for env, flag in (
            ({}, "--max-fail=1"),
            ({"NUCLEOS_GATE_NO_FAIL_FAST": "1"}, "--max-fail=50"),
            ({"NUCLEOS_GATE_NO_FAIL_FAST": "1", "NUCLEOS_GATE_MAX_FAIL": "all"}, "--no-fail-fast"),
        ):
            with self.subTest(env=env):
                self.assertIn(flag, steps("nextest", **env)[0][1].split())


if __name__ == "__main__":
    unittest.main()
