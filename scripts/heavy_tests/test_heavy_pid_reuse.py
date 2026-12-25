"""A dead holder whose pid Windows gave to another process (typically a service, which denies
OpenProcess) must not keep its record alive."""

import ctypes
import importlib.util
import json
import os
import shutil
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

HEAVY = Path(__file__).resolve().parent.parent / "heavy.py"
ACCESS_DENIED = 5
FAKE_PID = 4242


def load_heavy():
    spec = importlib.util.spec_from_file_location("heavy_pid_reuse_under_test", HEAVY)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


class _Call:
    """A stand-in for a ctypes function: accepts argtypes/restype, returns `value`."""

    def __init__(self, value):
        self.value = value

    def __call__(self, *args):
        return self.value


class _DeniedKernel32:
    def __init__(self):
        self.OpenProcess = _Call(None)
        self.GetExitCodeProcess = _Call(0)
        self.GetProcessTimes = _Call(0)
        self.CloseHandle = _Call(1)


class PidReuseTests(unittest.TestCase):
    def setUp(self) -> None:
        self.heavy = load_heavy()
        self.dir = Path(tempfile.mkdtemp(prefix="heavy-pidreuse-"))
        self.addCleanup(shutil.rmtree, self.dir, ignore_errors=True)

    def plant(self, ctime, mtime=None) -> Path:
        path = self.dir / str(FAKE_PID)
        path.write_text(json.dumps({"pid": FAKE_PID, "ctime": ctime}), encoding="utf-8")
        if mtime is not None:
            os.utime(path, (mtime, mtime))
        return path

    def legacy_start(self, start):
        """The pid is alive and started at `start` (unix seconds; None: unreadable)."""
        for name, value in (("proc_identity", lambda pid: (True, start)),
                            ("_start_unix", lambda s: s)):
            patcher = mock.patch.object(self.heavy, name, value)
            patcher.start()
            self.addCleanup(patcher.stop)

    def assert_reaped(self, path: Path) -> None:
        self.assertEqual(self.heavy._entries(self.dir), [])
        self.assertFalse(path.exists())

    def assert_kept(self, path: Path) -> None:
        self.assertEqual(len(self.heavy._entries(self.dir)), 1)
        self.assertIsNotNone(self.heavy._read_lock(path))
        self.assertTrue(path.exists())

    @unittest.skipUnless(os.name == "nt", "Windows liveness")
    def test_access_denied_pid_with_a_newer_start_is_reaped(self) -> None:
        path = self.plant(ctime=1_000)
        with mock.patch.object(ctypes, "WinDLL", lambda *a, **k: _DeniedKernel32()), \
                mock.patch.object(ctypes, "get_last_error", lambda: ACCESS_DENIED), \
                mock.patch.object(self.heavy, "_win_nt_ctime", lambda pid: 2_000):
            self.assert_reaped(path)

    @unittest.skipUnless(os.name == "nt", "Windows liveness")
    def test_access_denied_pid_with_an_unreadable_start_is_kept(self) -> None:
        path = self.plant(ctime=1_000)
        with mock.patch.object(ctypes, "WinDLL", lambda *a, **k: _DeniedKernel32()), \
                mock.patch.object(ctypes, "get_last_error", lambda: ACCESS_DENIED), \
                mock.patch.object(self.heavy, "_win_nt_ctime", lambda pid: None):
            self.assert_kept(path)

    def test_legacy_record_older_than_the_process_is_reaped(self) -> None:
        now = time.time()
        path = self.plant(ctime=None, mtime=now - 3600)
        self.legacy_start(now - 60)
        self.assert_reaped(path)

    def test_legacy_lock_older_than_the_process_is_reaped(self) -> None:
        now = time.time()
        path = self.plant(ctime=None, mtime=now - 3600)
        self.legacy_start(now - 60)
        self.assertIsNone(self.heavy._read_lock(path))
        self.assertFalse(path.exists())

    def test_legacy_record_newer_than_the_process_is_kept(self) -> None:
        now = time.time()
        path = self.plant(ctime=None, mtime=now - 60)
        self.legacy_start(now - 3600)
        self.assert_kept(path)

    def test_legacy_record_with_an_unreadable_start_is_kept(self) -> None:
        path = self.plant(ctime=None, mtime=time.time() - 3600)
        self.legacy_start(None)
        self.assert_kept(path)

    def test_own_start_converts_to_a_past_unix_time(self) -> None:
        start = self.heavy.proc_identity(os.getpid())[1]
        if start is None:
            self.skipTest("creation time unreadable here")
        started = self.heavy._start_unix(start)
        self.assertLessEqual(started, time.time())
        self.assertGreater(started, time.time() - 86400)

    @unittest.skipUnless(os.name == "nt", "NtQuerySystemInformation")
    def test_snapshot_ctime_equals_get_process_times(self) -> None:
        alive, ctime = self.heavy.proc_identity(os.getpid())
        self.assertTrue(alive)
        self.assertIsNotNone(ctime)
        self.assertEqual(self.heavy._win_nt_ctime(os.getpid()), ctime)


if __name__ == "__main__":
    unittest.main()
