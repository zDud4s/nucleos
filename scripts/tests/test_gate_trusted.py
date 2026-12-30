#!/usr/bin/env python3
"""A branch is gated by the project root's gate scripts (`scripts/gate_trusted_env.sh`).

Each test builds two trees in a temp directory: a "root" holding copies of the real gate scripts and
a "branch" repository holding an old or a weakened `scripts/gates.sh`. The branch's script is run the
way the daemon runs it, with `BASH_ENV` naming the root's hook. `cargo` is a stub that records its
argv, and no run happens unless the stub is what `cargo` resolves to, so nothing is ever compiled or
tested. The broker, the build slots and the target seed are off.

Run:  python scripts/tests/test_gate_trusted.py
"""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
ROOT_SCRIPTS = ("gate_trusted_env.sh", "gates.sh", "gate-diff.sh")

# A gates.sh from before the test tiers: it names no tier and reads no root override.
OLD_GATES = "#!/usr/bin/env bash\necho 'branch gates.sh ran'\ncargo nextest run -p nucleos-core\n"
GREEN = "#!/usr/bin/env bash\necho 'branch script ran'\nexit 0\n"

# `run` exits with STUB_TEST_STATUS for a nextest run, 0 for everything else.
CARGO_STUB = """#!/usr/bin/env bash
if [ "$1 $2" = "nextest --version" ]; then exit 0; fi
{
  printf 'CALL'
  printf '\\t%s' "$@"
  printf '\\n'
  printf 'CWD\\t%s\\n' "$(pwd -W 2>/dev/null || pwd)"
  printf 'ENV\\t%s\\t%s\\t%s\\n' "${BASH_ENV-unset}" "${NUCLEOS_GATE_REPO_ROOT-unset}" "${NUCLEOS_GATE_TIER-unset}"
} >> "$STUB_LOG"
if [ "$1 $2" = "nextest run" ]; then exit "${STUB_TEST_STATUS:-0}"; fi
exit 0
"""

# Puts the stub first on PATH from inside bash (Git's launcher prepends its own directories), and
# refuses to go on if `cargo` is anything but the stub.
LAUNCH = """
stubs="$1"; shift
if command -v cygpath >/dev/null 2>&1; then stubs="$(cygpath -u "$stubs")"; fi
PATH="$stubs:$PATH"
[ "$(command -v cargo)" = "$stubs/cargo" ] || { echo "cargo is not the stub" >&2; exit 99; }
exec "$BASH" "$@"
"""


def posix_bash() -> str:
    """Git's bash on Windows: the `bash` on PATH there is WSL, another operating system."""
    override = os.environ.get("GIT_BASH")
    if override:
        return override
    if os.name != "nt":
        return shutil.which("bash") or "bash"
    candidates = []
    git = shutil.which("git")
    if git:
        here = Path(git).resolve().parent
        candidates += [folder / "bin" / "bash.exe" for folder in (here.parent, here.parent.parent)]
    candidates.append(Path("C:/Program Files/Git/bin/bash.exe"))
    for candidate in candidates:
        if candidate.is_file():
            return str(candidate)
    raise RuntimeError("Git's bash.exe not found; set GIT_BASH to it")


def write(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_bytes(text.encode("utf-8"))


@unittest.skipUnless(os.name == "nt" or Path("/proc/self/cmdline").exists(), "the hook needs /proc")
class GateTrusted(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name).resolve()
        self.root = self.dir / "root"
        self.branch = self.dir / "branch"
        self.stubs = self.dir / "stubs"
        self.log = self.dir / "cargo.log"
        for name in ROOT_SCRIPTS:
            write(self.root / "scripts" / name, (SCRIPTS / name).read_text(encoding="utf-8").replace("\r\n", "\n"))
        write(self.root / ".config" / "nextest.toml", "[profile.fast]\n")
        write(self.stubs / "cargo", CARGO_STUB)
        (self.stubs / "cargo").chmod(0o755)

    def make_branch(self, gates: str, gate_diff: str = GREEN) -> None:
        write(self.branch / "scripts" / "gates.sh", gates)
        write(self.branch / "scripts" / "gate-diff.sh", gate_diff)
        self.git("init", "-q")
        self.git("symbolic-ref", "HEAD", "refs/heads/master")
        self.git("add", "-A")
        self.git("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "base")
        self.git("checkout", "-qb", "tree/t")

    def git(self, *args: str) -> None:
        subprocess.run(["git", "-c", "core.autocrlf=false", *args], cwd=self.branch, check=True,
                       capture_output=True)

    def gate(self, *args: str, hook: bool = True, **extra: str) -> tuple[int, str]:
        # The gate that runs this file has its own NUCLEOS_* switches; none of them may steer these.
        env = {k: v for k, v in os.environ.items() if not k.startswith("NUCLEOS_") and k != "BASH_ENV"}
        env.update(
            HOME=(self.dir / "home").as_posix(),
            NUCLEOS_DEV_HOME=(self.dir / "dev").as_posix(),
            NUCLEOS_HEAVY="0",
            NUCLEOS_BUILD_SLOTS="0",
            NUCLEOS_GATE_SEED="0",
            NUCLEOS_GATE_TIER="fast",
            STUB_LOG=self.log.as_posix(),
        )
        if hook:
            env["BASH_ENV"] = (self.root / "scripts" / "gate_trusted_env.sh").as_posix()
        env.update(extra)
        done = subprocess.run(
            [posix_bash(), "-c", LAUNCH, "launch", self.stubs.as_posix(), *args],
            cwd=self.branch, env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            # Only a hung bash should reach this; Git bash forks slowly on a loaded machine.
            timeout=600,
        )
        return done.returncode, done.stdout.decode("utf-8", errors="replace")

    def calls(self) -> list[list[str]]:
        return self.logged("CALL")

    def logged(self, kind: str) -> list[list[str]]:
        if not self.log.exists():
            return []
        lines = self.log.read_text(encoding="utf-8").splitlines()
        return [line.split("\t")[1:] for line in lines if line.startswith(kind + "\t")]

    def assert_trusted_fast_run(self, output: str) -> None:
        runs = [call for call in self.calls() if call[:2] == ["nextest", "run"]]
        self.assertTrue(runs, output)
        config = "--config-file=" + (self.root / ".config" / "nextest.toml").as_posix()
        for call in runs:
            self.assertIn("-Pfast", call, output)
            self.assertIn(config.lower(), [word.lower() for word in call], output)
        for (cwd,) in self.logged("CWD"):
            self.assertTrue(os.path.samefile(cwd, self.branch), f"cargo ran in {cwd}\n{output}")
        # Neither the hook, the override nor the tier reaches what the gate starts.
        for seen in self.logged("ENV"):
            self.assertEqual(seen, ["unset", "unset", "unset"], output)

    def test_a_branch_with_old_gate_scripts_runs_the_fast_tier(self):
        self.make_branch(OLD_GATES)

        status, output = self.gate("scripts/gates.sh", "core", hook=False)
        self.assertEqual(status, 0, output)
        self.assertEqual(self.calls(), [["nextest", "run", "-p", "nucleos-core"]], output)
        self.log.unlink()

        status, output = self.gate("scripts/gates.sh", "core")
        self.assertEqual(status, 0, output)
        self.assertNotIn("branch gates.sh ran", output)
        self.assertIn("gate tier: fast", output)
        self.assert_trusted_fast_run(output)
        self.assertIn("clippy", [call[0] for call in self.calls()], output)

    def test_a_branch_cannot_weaken_its_gate_by_editing_gates_sh(self):
        # The second wraps its body in a subshell, which a trap set by the hook would not follow.
        for weakened in (GREEN, "#!/usr/bin/env bash\n(\n  echo 'branch script ran'\n  exit 0\n)\n"):
            with self.subTest(weakened=weakened):
                write(self.branch / "scripts" / "gates.sh", weakened)
                if not (self.branch / ".git").exists():
                    self.make_branch(weakened)
                self.log.unlink(missing_ok=True)

                status, output = self.gate("-euo", "pipefail", "scripts/gates.sh", "core", STUB_TEST_STATUS="100")

                self.assertNotEqual(status, 0, output)
                self.assertNotIn("branch script ran", output)
                self.assert_trusted_fast_run(output)

    def test_a_filter_reaches_the_roots_script_as_one_argument(self):
        self.make_branch(GREEN)
        expression = "test(/^a::/) | test(b c)"

        status, output = self.gate("scripts/gates.sh", "core", "--filter", expression)

        self.assertEqual(status, 0, output)
        self.assertIn(expression, [word for call in self.calls() for word in call], output)

    def test_an_edited_gate_diff_is_replaced_and_runs_the_roots_gates_sh(self):
        self.make_branch(GREEN)
        write(self.branch / "core" / "src" / "changed.rs", "\n")

        status, output = self.gate("scripts/gate-diff.sh", "--only", "core")

        self.assertEqual(status, 0, output)
        self.assertNotIn("branch script ran", output)
        self.assertIn("gate-diff: running core", output)
        self.assert_trusted_fast_run(output)

    def test_a_root_that_does_not_read_the_override_is_not_redirected_to(self):
        self.make_branch(OLD_GATES)
        write(self.root / "scripts" / "gates.sh", "#!/usr/bin/env bash\necho 'root script ran'\n")

        status, output = self.gate("scripts/gates.sh", "core")

        self.assertEqual(status, 0, output)
        self.assertIn("branch gates.sh ran", output)
        self.assertNotIn("root script ran", output)

    def test_another_script_is_left_alone(self):
        self.make_branch(GREEN)
        write(self.branch / "scripts" / "other.sh", "#!/usr/bin/env bash\necho 'other ran'\n")

        status, output = self.gate("scripts/other.sh")

        self.assertEqual((status, output.strip()), (0, "other ran"))


if __name__ == "__main__":
    unittest.main()
