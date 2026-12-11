#!/usr/bin/env python3
"""The broker repeats a cargo run once, without sccache, when the sccache server dropped it
(ticket #799), and never repeats a run that has a diagnostic of its own.

    python -m pytest -q scripts/heavy_tests/test_heavy_sccache_retry.py
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
HEAVY = ROOT / "scripts" / "heavy.py"
sys.path.insert(0, str(ROOT / "scripts"))
from heavy_tests import heavy_sccache_retry as retry  # noqa: E402

DROP = """\
   Compiling nucleos-core v0.1.0
sccache: error: failed to execute compile
sccache: caused by: error reading compile response from server
sccache: caused by: Failed to read response header
sccache: caused by: An existing connection was forcibly closed by the remote host. (os error 10054)
error: could not compile `nucleos-core` (lib)
error: command `cargo test --no-run --message-format json-render-diagnostics` exited with code 101
"""

RUSTC_ERROR = """\
   Compiling nucleos-core v0.1.0
error[E0425]: cannot find value `x` in this scope
error: could not compile `nucleos-core` (lib) due to 1 previous error
"""

# Fails with $FAKE_OUTPUT while a wrapper is set; logs every call. (An empty variable may arrive
# unset through cargo.cmd, so both count as disabled.)
FAKE_CARGO = '''\
import json, os, sys
seen = [os.environ.get("RUSTC_WRAPPER"), os.environ.get("CARGO_BUILD_RUSTC_WRAPPER")]
with open(os.environ["FAKE_CALLS"], "a", encoding="utf-8") as f:
    f.write(json.dumps(seen) + "\\n")
if not any(seen):
    print("fake cargo: built without a wrapper", flush=True)
    sys.exit(0)
sys.stderr.write(os.environ["FAKE_OUTPUT"])
sys.exit(101)
'''


def watch(text: str) -> retry.Watch:
    w = retry.Watch()
    for line in text.encode().splitlines(keepends=True):
        w.tap(line)
    return w


class Matching(unittest.TestCase):
    def test_the_dropped_server_is_retried(self):
        self.assertTrue(watch(DROP).should_retry(101, {}))

    def test_a_success_is_not_retried(self):
        self.assertFalse(watch(DROP).should_retry(0, {}))

    def test_a_run_the_broker_stopped_is_not_retried(self):
        for key in ("stalled", "pressure", "preempted"):
            self.assertFalse(watch(DROP).should_retry(101, {key: True}), key)

    def test_the_bare_error_number_is_not_the_signature(self):
        self.assertFalse(watch("test counter_10054 ... ok\n(os error 10054)\n")
                         .should_retry(101, {}))

    def test_a_real_failure_beside_the_drop_stays_red(self):
        for extra in ("error[E0425]: cannot find value `x` in this scope\n",
                      "error: unused variable: `x`\n",
                      "thread 'a' panicked at src/lib.rs:1:1:\n",
                      "test result: FAILED. 0 passed; 1 failed\n",
                      "        FAIL [   0.1s] nucleos-core a::b\n"):
            self.assertFalse(watch(DROP + extra).should_retry(101, {}), extra)

    def test_both_wrapper_variables_are_emptied(self):
        env = retry.without_sccache({"RUSTC_WRAPPER": "sccache", "PATH": "p"})
        self.assertEqual(env, {"RUSTC_WRAPPER": "", "CARGO_BUILD_RUSTC_WRAPPER": "", "PATH": "p"})

    def test_an_isolated_broker_starts_no_server(self):
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_DIR": "x"}):
            with mock.patch.object(retry.subprocess, "run") as spawned:
                retry.ensure_server("sccache", {})
        spawned.assert_not_called()


class Broker(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="heavy-sccache-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        script = self.tmp / "fake_cargo.py"
        script.write_text(FAKE_CARGO, encoding="utf-8")
        if os.name == "nt":
            self.cargo = self.tmp / "cargo.cmd"
            self.cargo.write_text(
                f'@echo off\r\n"{sys.executable}" "{script}" %*\r\nexit /b %ERRORLEVEL%\r\n',
                encoding="utf-8")
        else:
            self.cargo = self.tmp / "cargo"
            self.cargo.write_text(f'#!/bin/sh\nexec "{sys.executable}" "{script}" "$@"\n',
                                  encoding="utf-8")
            self.cargo.chmod(0o755)

    def broker(self, output: str):
        env = {k: v for k, v in os.environ.items() if not k.startswith("NUCLEOS_HEAVY")}
        env.update(RUSTC_WRAPPER="fake-wrapper", CARGO_BUILD_RUSTC_WRAPPER="fake-wrapper")
        env.update(NUCLEOS_HEAVY_DIR=str(self.tmp / "state"), NUCLEOS_HEAVY_CAPACITY="4",
                   NUCLEOS_HEAVY_POLL_S="0.1", NUCLEOS_HEAVY_FAILFIRST="0",
                   FAKE_CALLS=str(self.tmp / "calls"), FAKE_OUTPUT=output)
        done = subprocess.run(
            [sys.executable, str(HEAVY), "--", str(self.cargo), "test", "sccache-retry"],
            env=env, cwd=str(ROOT), capture_output=True, text=True, timeout=120)
        calls = [json.loads(x) for x in (self.tmp / "calls").read_text().splitlines()]
        log = (self.tmp / "state" / "log.jsonl").read_text(encoding="utf-8")
        return done, calls, json.loads(log.splitlines()[-1])

    def test_a_dropped_server_runs_once_more_without_sccache(self):
        done, calls, row = self.broker(DROP)
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertEqual(len(calls), 2)
        self.assertEqual(calls[0], ["fake-wrapper", "fake-wrapper"])
        self.assertFalse(any(calls[1]), calls[1])
        self.assertEqual(done.stderr.count("heavy: the sccache server dropped the compile"), 1)
        self.assertEqual((row["sccache_retry"], row["sccache_first_exit"], row["exit"]),
                         (True, 101, 0))

    def test_a_rustc_error_is_not_retried(self):
        done, calls, row = self.broker(RUSTC_ERROR)
        self.assertEqual(done.returncode, 101, done.stderr)
        self.assertEqual(len(calls), 1)
        self.assertNotIn("sccache_retry", row)


if __name__ == "__main__":
    unittest.main()
