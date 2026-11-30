#!/usr/bin/env python3
"""Tests for the broker mutex on an unwritable state dir (read-only sandbox): a mkdir of
`.mutex` that keeps failing with PermissionError while nothing exists there is not contention.
It raises MutexUnwritable (not MutexBusy) so the broker fails open and runs unbrokered."""

from __future__ import annotations

import importlib.util
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("heavy", ROOT / "scripts" / "heavy.py")
heavy = importlib.util.module_from_spec(spec)
spec.loader.exec_module(heavy)


class MutexUnwritableTest(unittest.TestCase):
    def test_an_unwritable_state_dir_raises_unwritable_not_busy(self):
        real_mkdir = Path.mkdir

        def deny(path, *a, **kw):
            if path.name == ".mutex":
                raise PermissionError(13, "denied")
            return real_mkdir(path, *a, **kw)

        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(Path, "mkdir", deny), \
                mock.patch.object(heavy.time, "sleep", lambda _d: None):
            with self.assertRaises(heavy.MutexUnwritable) as cm:
                heavy.Mutex(Path(tmp), timeout=30).acquire()
        self.assertNotIsInstance(cm.exception, TimeoutError)
        self.assertNotIsInstance(cm.exception, heavy.MutexBusy)

    def test_the_fail_open_path_catches_the_unwritable_error(self):
        src = (ROOT / "scripts" / "heavy.py").read_text(encoding="utf-8")
        busy = src.index("except MutexBusy as exc:")
        # MutexBusy has its own handler; the generic fail-open `except Exception` follows it.
        self.assertIn("except Exception as exc:", src[busy:busy + 3000])
        self.assertTrue(issubclass(heavy.MutexUnwritable, Exception))
        self.assertFalse(issubclass(heavy.MutexUnwritable, heavy.MutexBusy))


if __name__ == "__main__":
    unittest.main()
