"""heavy._anomaly_trigger: the post-run hook that lets one broker per machine spawn a detached
`dev_anomalies.py tick` (spec 2026-12-14-dev-anomalies-design, "Execucao"). It must stay silent,
cheap (one stat on the hot path) and never raise. Also covers the release side: the tick removes
the lock it was spawned under."""

from __future__ import annotations

import importlib.util
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

SCRIPTS = Path(__file__).resolve().parent.parent
HEAVY = SCRIPTS / "heavy.py"

STALE_LOCK_S = 300
FRESH_TICK_S = 900


def load_module(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    sys.modules[name] = mod
    spec.loader.exec_module(mod)
    return mod


class AnomalyTriggerTests(unittest.TestCase):
    def setUp(self) -> None:
        self.heavy = load_module("heavy_anomaly_trigger_under_test", HEAVY)
        self.addCleanup(sys.modules.pop, "heavy_anomaly_trigger_under_test", None)
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)
        self.adir = self.dir / "anomalies"
        self.last_tick = self.adir / "last_tick"
        self.lock = self.adir / "tick.lock"
        env = mock.patch.dict(os.environ)
        env.start()
        self.addCleanup(env.stop)
        os.environ.pop("NUCLEOS_DEV_ANOMALIES", None)

    def make_file(self, path: Path, age_s: float) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text("x")
        t = time.time() - age_s
        os.utime(path, (t, t))

    def trigger(self, row: dict | None = None):
        row = {"exit": 0} if row is None else row
        with mock.patch.object(self.heavy.subprocess, "Popen") as popen:
            result = self.heavy._anomaly_trigger(self.dir, row)
        return result, popen

    def test_recent_last_tick_skips_spawn_and_creates_no_lock(self) -> None:
        self.make_file(self.last_tick, 60)
        _, popen = self.trigger()
        popen.assert_not_called()
        self.assertFalse(self.lock.exists())

    def test_missing_last_tick_spawns_once_detached_and_takes_lock(self) -> None:
        self.adir.mkdir(parents=True)
        result, popen = self.trigger()
        self.assertIsNone(result)
        popen.assert_called_once()
        argv = popen.call_args.args[0]
        self.assertEqual(argv[0], sys.executable)
        self.assertEqual(Path(argv[1]).name, "dev_anomalies.py")
        self.assertEqual(Path(argv[1]).parent.resolve(), SCRIPTS)
        self.assertEqual(argv[-2:], [argv[1], "tick"])
        kw = popen.call_args.kwargs
        self.assertEqual(kw["stdin"], subprocess.DEVNULL)
        self.assertEqual(kw["stdout"], subprocess.DEVNULL)
        self.assertEqual(Path(kw["stderr"].name), self.adir / "tick.err")
        self.assertIs(kw["close_fds"], True)
        if sys.platform == "win32":
            self.assertEqual(kw["creationflags"], 0x8 | 0x200 | 0x08000000 | 0x01000000)
        else:
            self.assertIs(kw["start_new_session"], True)
        self.assertTrue(self.lock.exists())

    def test_missing_anomalies_dir_is_created_and_spawns(self) -> None:
        self.assertFalse(self.adir.exists())
        _, popen = self.trigger()
        popen.assert_called_once()
        self.assertTrue(self.lock.exists())

    def test_old_last_tick_spawns(self) -> None:
        self.make_file(self.last_tick, 20 * 60)
        _, popen = self.trigger()
        popen.assert_called_once()

    def test_fresh_lock_skips_spawn(self) -> None:
        self.make_file(self.lock, 60)
        _, popen = self.trigger()
        popen.assert_not_called()
        self.assertTrue(self.lock.exists())

    def test_stale_lock_is_replaced_and_spawns(self) -> None:
        self.make_file(self.lock, 6 * 60)
        _, popen = self.trigger()
        popen.assert_called_once()
        self.assertTrue(self.lock.exists())
        self.assertLess(time.time() - self.lock.stat().st_mtime, STALE_LOCK_S)

    def test_trigger_never_waits_on_the_spawned_process(self) -> None:
        self.adir.mkdir(parents=True)
        _, popen = self.trigger()
        child = popen.return_value
        child.wait.assert_not_called()
        child.communicate.assert_not_called()
        child.poll.assert_not_called()

    def test_popen_oserror_is_swallowed_and_lock_removed(self) -> None:
        self.adir.mkdir(parents=True)
        with mock.patch.object(self.heavy.subprocess, "Popen", side_effect=OSError("boom")):
            result = self.heavy._anomaly_trigger(self.dir, {"exit": 0})
        self.assertIsNone(result)
        self.assertFalse(self.lock.exists())

    @unittest.skipUnless(sys.platform == "win32", "Windows job objects")
    def test_breakaway_refused_retries_without_it(self) -> None:
        self.adir.mkdir(parents=True)
        calls = []

        def popen(argv, **kw):
            calls.append(kw["creationflags"])
            if kw["creationflags"] & 0x01000000:
                raise PermissionError("job forbids breakaway")
            return mock.Mock()

        with mock.patch.object(self.heavy.subprocess, "Popen", side_effect=popen):
            result = self.heavy._anomaly_trigger(self.dir, {"exit": 0})
        self.assertIsNone(result)
        self.assertEqual(calls, [0x8 | 0x200 | 0x08000000 | 0x01000000, 0x8 | 0x200 | 0x08000000])
        self.assertTrue(self.lock.exists())

    @unittest.skipUnless(sys.platform == "win32", "Windows job objects")
    def test_both_spawns_refused_removes_lock_without_raising(self) -> None:
        self.adir.mkdir(parents=True)
        with mock.patch.object(self.heavy.subprocess, "Popen", side_effect=PermissionError("no")) as popen:
            result = self.heavy._anomaly_trigger(self.dir, {"exit": 0})
        self.assertIsNone(result)
        self.assertEqual(popen.call_count, 2)
        self.assertFalse(self.lock.exists())

    def test_tick_err_is_appended_and_bounded(self) -> None:
        self.adir.mkdir(parents=True)
        err = self.adir / "tick.err"
        err.write_bytes(b"x" * (64 * 1024 + 1))
        self.trigger()
        self.assertLessEqual(err.stat().st_size, 64 * 1024)
        err.write_bytes(b"keep\n")
        self.lock.unlink()
        self.trigger()
        self.assertEqual(err.read_bytes(), b"keep\n")

    def test_unexpected_error_in_stat_is_swallowed(self) -> None:
        with mock.patch.object(self.heavy.os, "stat", side_effect=RuntimeError("boom")), \
                mock.patch.object(self.heavy.subprocess, "Popen") as popen:
            result = self.heavy._anomaly_trigger(self.dir, {"exit": 0})
        self.assertIsNone(result)
        popen.assert_not_called()

    def test_unexpected_error_in_lock_open_is_swallowed(self) -> None:
        self.adir.mkdir(parents=True)
        with mock.patch.object(self.heavy.os, "open", side_effect=RuntimeError("boom")), \
                mock.patch.object(self.heavy.subprocess, "Popen") as popen:
            result = self.heavy._anomaly_trigger(self.dir, {"exit": 0})
        self.assertIsNone(result)
        popen.assert_not_called()

    def test_nothing_is_printed(self) -> None:
        import contextlib
        import io

        out, err = io.StringIO(), io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(err):
            with mock.patch.object(self.heavy.subprocess, "Popen", side_effect=OSError("boom")):
                self.heavy._anomaly_trigger(self.dir, {"exit": 0})
        self.assertEqual(out.getvalue(), "")
        self.assertEqual(err.getvalue(), "")

    def test_exit_75_row_does_nothing_at_all(self) -> None:
        with mock.patch.object(self.heavy.os, "stat") as stat, \
                mock.patch.object(self.heavy.subprocess, "Popen") as popen:
            result = self.heavy._anomaly_trigger(self.dir, {"exit": 75})
        self.assertIsNone(result)
        stat.assert_not_called()
        popen.assert_not_called()
        self.assertFalse(self.lock.exists())

    def test_env_kill_switch_skips_spawn(self) -> None:
        os.environ["NUCLEOS_DEV_ANOMALIES"] = "0"
        with mock.patch.object(self.heavy.os, "stat") as stat:
            _, popen = self.trigger()
        stat.assert_not_called()
        popen.assert_not_called()
        self.assertFalse(self.lock.exists())

    def test_call_site_follows_append_log_in_the_main_run_path(self) -> None:
        src = HEAVY.read_text(encoding="utf-8")
        needle = "append_log(row, directory)"
        start = src.index(needle)
        # Bounds of the function holding that call.
        head = src.rfind("\ndef ", 0, start)
        tail = src.find("\ndef ", start)
        body = src[head:tail if tail != -1 else len(src)]
        after = src[start:tail if tail != -1 else len(src)]
        self.assertIn("_anomaly_trigger(", after, "no trigger call after append_log in " + body[:60])

    def test_missing_detector_is_reported_once_not_silently(self) -> None:
        self.adir.mkdir(parents=True)
        with mock.patch.object(Path, "is_file", lambda p: p.name != "dev_anomalies.py"), \
                mock.patch.object(self.heavy.subprocess, "Popen") as popen:
            self.heavy._anomaly_trigger(self.dir, {"exit": 0})
            status = self.adir / "trigger.status"
            self.assertTrue(status.is_file() or status.exists())
            first = status.read_text(encoding="utf-8").splitlines()
            self.lock.unlink(missing_ok=True)
            self.heavy._anomaly_trigger(self.dir, {"exit": 0})
        popen.assert_not_called()
        self.assertEqual(len(first), 1)
        self.assertIn("dev_anomalies.py", first[0])
        self.assertEqual(status.read_text(encoding="utf-8").splitlines(), first)
        self.assertFalse(self.lock.exists())

    def test_spawn_error_is_reported_once(self) -> None:
        self.adir.mkdir(parents=True)
        with mock.patch.object(self.heavy.subprocess, "Popen", side_effect=OSError("boom")):
            self.heavy._anomaly_trigger(self.dir, {"exit": 0})
            self.heavy._anomaly_trigger(self.dir, {"exit": 0})
        lines = (self.adir / "trigger.status").read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(lines), 1)
        self.assertIn("boom", lines[0])

    def test_held_peak_loop_runs_the_trigger_during_a_job(self) -> None:
        import threading

        stop = threading.Event()
        with mock.patch.object(self.heavy, "_anomaly_trigger") as trig, \
                mock.patch.object(self.heavy, "_update_own_held", return_value=True):
            stop.set()
            self.heavy._watch_held_peak(self.dir, None, stop)
        trig.assert_called_once()


class StagedBrokerTests(unittest.TestCase):
    def test_staged_broker_includes_dev_anomalies_and_its_imports(self) -> None:
        import ast

        heavy = load_module("heavy_staging_under_test", HEAVY)
        self.addCleanup(sys.modules.pop, "heavy_staging_under_test", None)
        staged = {p.name for p in SCRIPTS.glob("heavy*.py")} | set(heavy.STAGED_EXTRA)
        self.assertIn("dev_anomalies.py", staged)
        local = {p.stem for p in SCRIPTS.glob("*.py")}
        for name in sorted(staged):
            tree = ast.parse((SCRIPTS / name).read_text(encoding="utf-8"))
            for node in ast.walk(tree):
                if isinstance(node, ast.Import):
                    mods = [a.name.split(".")[0] for a in node.names]
                elif isinstance(node, ast.ImportFrom) and node.level == 0 and node.module:
                    mods = [node.module.split(".")[0]]
                else:
                    continue
                for mod in mods:
                    if mod in local:
                        self.assertIn(mod + ".py", staged, f"{name} imports {mod}, not staged")


class TickReleasesLockTests(unittest.TestCase):
    def test_tick_removes_the_tick_lock(self) -> None:
        da = load_module("dev_anomalies_trigger_under_test", SCRIPTS / "dev_anomalies.py")
        self.addCleanup(sys.modules.pop, "dev_anomalies_trigger_under_test", None)
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            (base / "log.jsonl").write_text("")
            lock = base / "anomalies" / "tick.lock"
            lock.parent.mkdir(parents=True)
            lock.write_text("")
            da.tick(base)
            self.assertFalse(lock.exists())

    def test_tick_without_a_lock_still_does_not_raise(self) -> None:
        da = load_module("dev_anomalies_trigger_under_test2", SCRIPTS / "dev_anomalies.py")
        self.addCleanup(sys.modules.pop, "dev_anomalies_trigger_under_test2", None)
        with tempfile.TemporaryDirectory() as tmp:
            base = Path(tmp)
            (base / "log.jsonl").write_text("")
            da.tick(base)
            self.assertFalse((base / "anomalies" / "tick.lock").exists())


if __name__ == "__main__":
    unittest.main()
