#!/usr/bin/env python3
"""Tests for the broker mutex on an unwritable state dir (read-only sandbox): a mkdir of
`.mutex` that keeps failing with PermissionError while nothing exists there, AND a write probe of
the dir that fails too, is not contention. It raises MutexUnwritable (not MutexBusy) so the broker
fails open and runs unbrokered. A writable dir whose `.mutex` mkdir is denied stays busy."""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("heavy", ROOT / "scripts" / "heavy.py")
heavy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(heavy)


def _deny_mutex_mkdir():
    real_mkdir = Path.mkdir

    def deny(path, *a, **kw):
        if path.name == ".mutex":
            raise PermissionError(13, "denied")
        return real_mkdir(path, *a, **kw)

    return deny


class MutexUnwritableTest(unittest.TestCase):
    def test_an_unwritable_state_dir_raises_unwritable_not_busy(self):
        # The write probe fails too: a read-only state dir refuses a plain file as well.
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(Path, "mkdir", _deny_mutex_mkdir()), \
                mock.patch.object(heavy, "_dir_writable", lambda _d: False), \
                mock.patch.object(heavy.time, "sleep", lambda _d: None):
            with self.assertRaises(heavy.MutexUnwritable) as cm:
                heavy.Mutex(Path(tmp), timeout=30).acquire()
        self.assertNotIsInstance(cm.exception, TimeoutError)
        self.assertNotIsInstance(cm.exception, heavy.MutexBusy)

    def test_a_writable_dir_with_a_denied_mutex_mkdir_stays_busy(self):
        clock = [1000.0]

        def fake_time():
            clock[0] += 1.0
            return clock[0]

        # The real probe runs: the dir accepts a file, so the denial is contention, not read-only.
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(Path, "mkdir", _deny_mutex_mkdir()), \
                mock.patch.object(heavy.time, "time", fake_time), \
                mock.patch.object(heavy.time, "sleep", lambda _d: None):
            self.assertTrue(heavy._dir_writable(Path(tmp)))
            with self.assertRaises(heavy.MutexBusy):
                heavy.Mutex(Path(tmp), timeout=3).acquire()
            leftovers = [p.name for p in Path(tmp).iterdir() if "probe" in p.name]
            self.assertEqual([], leftovers)

    def test_the_write_probe_reports_a_missing_dir_as_unwritable(self):
        with tempfile.TemporaryDirectory() as tmp:
            self.assertFalse(heavy._dir_writable(Path(tmp) / "absent"))

    def test_the_fail_open_path_catches_the_unwritable_error(self):
        src = (ROOT / "scripts" / "heavy.py").read_text(encoding="utf-8")
        busy = src.index("except MutexBusy as exc:")
        # MutexBusy has its own handler; the generic fail-open `except Exception` follows it.
        self.assertIn("except Exception as exc:", src[busy:busy + 3000])
        self.assertTrue(issubclass(heavy.MutexUnwritable, Exception))
        self.assertFalse(issubclass(heavy.MutexUnwritable, heavy.MutexBusy))


if __name__ == "__main__":
    unittest.main()
