#!/usr/bin/env python3
"""The opt-in `sandbox` group of scripts/gates.sh, driven with a fake cargo.

Hermetic: gates.sh is copied into a temporary directory with no Cargo workspace, and `cargo` and
`uname` are exported shell functions, which win over anything on PATH. No build, logon or probe
happens, and the same cases run on Windows and Linux.
"""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parents[1]

# The probe's contract: 0 passed, 1 a check failed, 7 not installed.
FAKES = r"""
uname() { echo "$FAKE_UNAME"; }
cargo() {
  printf '%s\n' "$*" >> "$FAKE_LOG"
  case " $* " in
    *" --sandbox-probe "*)
      [ "$FAKE_PROBE" = 7 ] && echo "sandbox: not installed"
      return "$FAKE_PROBE" ;;
  esac
  return 0
}
export -f uname cargo
exec "$BASH" scripts/gates.sh sandbox
"""


def posix_bash() -> str:
    """Git's bash on Windows: the `bash` on PATH there may be WSL's."""
    if os.name != "nt":
        return shutil.which("bash") or "bash"
    if os.environ.get("GIT_BASH"):
        return os.environ["GIT_BASH"]
    git = shutil.which("git")
    if git:
        for parent in Path(git).resolve().parents:
            candidate = parent / "bin" / "bash.exe"
            if candidate.is_file():
                return str(candidate)
    raise RuntimeError("Git bash not found; set GIT_BASH")


class SandboxGroup(unittest.TestCase):
    def gate(self, probe: int, keep_going: str = "0", uname: str = "MINGW64_NT-10.0"):
        """Runs `gates.sh sandbox`; returns (exit code, output, cargo calls)."""
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            repo = root / "repo"
            (repo / "scripts").mkdir(parents=True)
            shutil.copy(SCRIPTS / "gates.sh", repo / "scripts" / "gates.sh")
            for name in ("main", "home", "tmp"):
                (root / name).mkdir()
            log = root / "cargo.log"
            env = {
                k: v
                for k, v in os.environ.items()
                if not k.startswith(("NUCLEOS_", "GIT_", "BASH_FUNC_"))
            }
            env.update(
                FAKE_LOG=log.as_posix(),
                FAKE_PROBE=str(probe),
                FAKE_UNAME=uname,
                GIT_CEILING_DIRECTORIES=str(root),
                NUCLEOS_HEAVY="0",
                NUCLEOS_HEAVY_MAIN=(root / "main").as_posix(),
                NUCLEOS_BUILD_SLOTS="0",
                NUCLEOS_DEV_HOME=(root / "home").as_posix(),
                NUCLEOS_GATE_KEEP_GOING=keep_going,
                TMPDIR=(root / "tmp").as_posix(),
            )
            done = subprocess.run(
                [posix_bash(), "-c", FAKES],
                cwd=repo,
                env=env,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=120,
            )
            calls = log.read_text(encoding="utf-8").splitlines() if log.exists() else []
            return done.returncode, done.stdout + done.stderr, calls

    def test_no_installed_sandbox_is_red_and_stops_before_the_account_tests(self):
        for keep_going in ("0", "1"):
            with self.subTest(keep_going=keep_going):
                code, out, calls = self.gate(probe=7, keep_going=keep_going)
                self.assertEqual(code, 1, out)
                self.assertIn("sandbox: not installed", out)
                self.assertIn("FAIL sandbox: probe", out)
                self.assertIn("gates FAILED:", out)
                self.assertRegex(out, r"not run, after the first red step:\s+sandbox: test")
                self.assertNotIn("all gates green", out)
                # One call in total: the probe, once, and no account test.
                self.assertEqual(len(calls), 1, calls)
                self.assertIn("--sandbox-probe", calls[0])

    def test_a_failed_check_is_red_and_the_probe_is_not_retried(self):
        code, out, calls = self.gate(probe=1, keep_going="1")
        self.assertEqual(code, 1, out)
        self.assertEqual(len(calls), 1, calls)

    def test_a_passing_probe_goes_on_to_the_account_tests(self):
        code, out, calls = self.gate(probe=0)
        self.assertEqual(code, 0, out)
        self.assertIn("--sandbox-probe", calls[0])
        self.assertIn("-p nucleos-daemon", calls[0])
        self.assertEqual(sum("--sandbox-probe" in c for c in calls), 1, calls)
        self.assertTrue(any(c.startswith("nextest run ") for c in calls), calls)

    def test_another_platform_is_red_and_runs_nothing(self):
        code, out, calls = self.gate(probe=0, uname="Linux")
        self.assertEqual(code, 1, out)
        self.assertEqual(calls, [])


class OptIn(unittest.TestCase):
    def test_only_the_sandbox_target_reaches_the_probe_and_the_account_tests(self):
        lines = (SCRIPTS / "gates.sh").read_text(encoding="utf-8").splitlines()
        start = lines.index('if [ "$target" = sandbox ]; then')
        end = lines.index("fi", start)
        reaching = [
            i
            for i, line in enumerate(lines)
            if not line.lstrip().startswith("#")
            and ("--sandbox-probe" in line or "ignored-only" in line or "--ignored" in line)
        ]
        self.assertTrue(reaching)
        self.assertTrue(all(start < i < end for i in reaching), reaching)

    def test_the_diff_gate_never_selects_it(self):
        text = (SCRIPTS / "gate-diff.sh").read_text(encoding="utf-8")
        code = [line for line in text.splitlines() if not line.lstrip().startswith("#")]
        self.assertFalse([line for line in code if "sandbox" in line])


if __name__ == "__main__":
    unittest.main()
