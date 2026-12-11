"""heavy_sccache_server (#805): every process/socket call is mocked; no real server is touched."""

import os
import subprocess
import sys
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import heavy_sccache_server as m  # noqa: E402

ENV = {"SCCACHE_SERVER_PORT": "4226", "SCCACHE_DIR": "C:\\c", "SCCACHE_CACHE_SIZE": "10G"}


class EnsureServerTests(unittest.TestCase):
    def setUp(self):
        p = mock.patch.dict(os.environ, {}, clear=False)
        p.start()
        os.environ.pop("NUCLEOS_HEAVY_NO_SCCACHE_SERVER", None)
        self.addCleanup(p.stop)
        nt = mock.patch.object(m.os, "name", "nt")
        nt.start()
        self.addCleanup(nt.stop)

    def test_non_windows_is_a_noop(self):
        with mock.patch.object(m.os, "name", "posix"), \
                mock.patch.object(m.subprocess, "Popen") as popen:
            self.assertEqual(m.ensure_server(ENV, "sccache"), "skip")
            popen.assert_not_called()

    def test_no_exe_or_bad_port_or_switch_skips(self):
        with mock.patch.object(m.subprocess, "Popen") as popen:
            self.assertEqual(m.ensure_server(ENV, None), "skip")
            self.assertEqual(m.ensure_server({"SCCACHE_SERVER_PORT": "x"}, "s"), "skip")
            os.environ["NUCLEOS_HEAVY_NO_SCCACHE_SERVER"] = "1"
            self.assertEqual(m.ensure_server(ENV, "s"), "skip")
            popen.assert_not_called()

    def test_server_already_up_spawns_nothing(self):
        with mock.patch.object(m, "server_up", return_value=True), \
                mock.patch.object(m.subprocess, "Popen") as popen, \
                mock.patch.object(m.subprocess, "run") as run:
            self.assertEqual(m.ensure_server(ENV, "s"), "up")
            popen.assert_not_called()
            run.assert_not_called()

    def test_breakaway_spawn_used_first(self):
        up = iter([False, True])
        with mock.patch.object(m, "server_up", side_effect=lambda *a, **k: next(up)), \
                mock.patch.object(m.subprocess, "Popen") as popen, \
                mock.patch.object(m.subprocess, "run") as run:
            self.assertEqual(m.ensure_server(ENV, "s"), "breakaway")
            flags = popen.call_args.kwargs["creationflags"]
            self.assertTrue(flags & m.CREATE_BREAKAWAY_FROM_JOB)
            self.assertEqual(popen.call_args.args[0], ["s", "--start-server"])
            run.assert_not_called()

    def test_job_forbids_breakaway_falls_back_to_wmi(self):
        up = iter([False, False, True])
        with mock.patch.object(m, "server_up", side_effect=lambda *a, **k: next(up)), \
                mock.patch.object(m.subprocess, "Popen", side_effect=OSError(5, "denied")), \
                mock.patch.object(m.subprocess, "run",
                                  return_value=mock.Mock(returncode=0)) as run:
            self.assertEqual(m.ensure_server(ENV, "s"), "wmi")
            ps = run.call_args.args[0][-1]
            self.assertIn("Win32_Process", ps)
            self.assertIn("SCCACHE_SERVER_PORT=4226", ps)

    def test_everything_failing_returns_failed_never_raises(self):
        with mock.patch.object(m, "server_up", return_value=False), \
                mock.patch.object(m.subprocess, "Popen", side_effect=OSError), \
                mock.patch.object(m.subprocess, "run",
                                  side_effect=subprocess.TimeoutExpired("p", 1)):
            self.assertEqual(m.ensure_server(ENV, "s"), "failed")
        with mock.patch.object(m, "_port", side_effect=RuntimeError):
            self.assertEqual(m.ensure_server(ENV, "s"), "failed")

    def test_wmi_command_forwards_only_set_sccache_vars(self):
        cmd = m.wmi_command("C:\\x\\sccache.exe", ENV)
        self.assertIn('set "SCCACHE_DIR=C:\\c"', cmd)
        self.assertNotIn("SCCACHE_LOG", cmd)
        self.assertTrue(cmd.endswith('"C:\\x\\sccache.exe" --start-server'))


if __name__ == "__main__":
    unittest.main()
