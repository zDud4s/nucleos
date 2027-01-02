"""`gates.sh core` under NUCLEOS_GATE_LIGHT=1: `cargo check` of the touched crates, then their tests,
and no clippy. The real script runs against a fake `cargo`; `GIT_BASH` overrides the bash used.
"""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

FAKE_CARGO = """#!/bin/sh
[ "$1 $2" = "nextest --version" ] && exit 0
echo "$*" >> "$FAKE_CALLS"
"""


def bash() -> str:
    override = os.environ.get("GIT_BASH")
    if override:
        return override
    if os.name == "nt":
        git = shutil.which("git")
        here = Path(git).resolve().parent if git else Path("C:/Program Files/Git/cmd")
        for folder in (here.parent, here.parent.parent, Path("C:/Program Files/Git")):
            candidate = folder / "bin" / "bash.exe"
            if candidate.is_file():
                return str(candidate)
    return shutil.which("bash") or "bash"


def core_steps(light: str) -> tuple[list[str], str]:
    """The compiling cargo calls of one `gates.sh core` narrowed to one crate, and its output."""
    with tempfile.TemporaryDirectory() as tmp:
        work = Path(tmp)
        (work / "bin").mkdir()
        cargo = work / "bin" / "cargo"
        cargo.write_bytes(FAKE_CARGO.encode())
        cargo.chmod(0o755)
        calls = work / "calls"
        env = {key: value for key, value in os.environ.items()
               if not key.startswith("NUCLEOS_") and key != "CARGO_TARGET_DIR"}
        env.update(NUCLEOS_DEV_HOME=(work / "dev").as_posix(), NUCLEOS_HEAVY_MAIN=work.as_posix(),
                   NUCLEOS_HEAVY="0", NUCLEOS_BUILD_SLOTS="0", NUCLEOS_GATE_KEEP_GOING="1",
                   NUCLEOS_GATE_CRATES="nucleos-daemon", NUCLEOS_GATE_LIGHT=light,
                   FAKE_CALLS=calls.as_posix())
        script = 'cd "$1" && fake="$(cd "$2" && pwd)" && PATH="$fake:$PATH" exec bash scripts/gates.sh core'
        done = subprocess.run([bash(), "-c", script, "core", ROOT.as_posix(), (work / "bin").as_posix()],
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=env, timeout=600)
        output = done.stdout.decode("utf-8", errors="replace")
        lines = calls.read_text().splitlines() if calls.is_file() else []
        return [line for line in lines if line.startswith(("check ", "clippy ", "nextest run "))], output


class LightGate(unittest.TestCase):
    def test_a_light_gate_checks_then_tests_the_touched_crates_and_never_lints(self):
        steps, output = core_steps("1")
        self.assertEqual([line.split()[0] for line in steps], ["check", "nextest"], output[-3000:])
        for line in steps:
            self.assertIn("-p nucleos-daemon", line)
            self.assertNotIn("nucleos-core", line)
        self.assertIn("--all-targets", steps[0])

    def test_without_the_variable_the_gate_lints_as_before(self):
        steps, output = core_steps("")
        self.assertEqual([line.split()[0] for line in steps], ["clippy", "nextest"], output[-3000:])


if __name__ == "__main__":
    unittest.main()
