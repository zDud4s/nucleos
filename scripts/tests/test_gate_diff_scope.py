#!/usr/bin/env python3
"""The crate narrowing of scripts/gate-diff.sh: which paths gate which workspace crates.

Hermetic: gate-diff.sh and gates.sh are copied into a temporary directory with a few module roots
and no Cargo workspace, the changed paths come from NUCLEOS_GATE_PATHS_FILE, the repo checks are
stubs, and `cargo` is an exported shell function that only records its arguments. No build or real
gate starts.
"""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parents[1]

FAKES = r"""
cargo() { printf '%s\n' "$*" >> "$FAKE_LOG"; return 0; }
export -f cargo
exec "$BASH" scripts/gate-diff.sh "$@"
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


# One module per root, so that each crate has a source file of its own.
ROOTS = {
    "lib.rs": "pub mod seed;\n",
    "app.rs": "mod fleet;\n",
    "http_lib.rs": "mod http;\n",
    "main.rs": "mod cli;\n",
}


def gate_diff(paths, *args):
    """Runs gate-diff.sh over `paths`; returns (output, cargo calls, repo checks run)."""
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        repo = root / "repo"
        (repo / "scripts").mkdir(parents=True)
        (repo / "core" / "src").mkdir(parents=True)
        for name in ("gate-diff.sh", "gates.sh"):
            shutil.copy(SCRIPTS / name, repo / "scripts" / name)
        checks = root / "checks.log"
        for name in ("check_invariants.py", "comment_history.py"):
            (repo / "scripts" / name).write_text(
                f"with open({checks.as_posix()!r}, 'a') as log:\n    log.write('{name}\\n')\n",
                encoding="utf-8",
            )
        for name, text in ROOTS.items():
            (repo / "core" / "src" / name).write_text(text, encoding="utf-8")
        for name in ("main", "home", "tmp"):
            (root / name).mkdir()
        changed = root / "paths.txt"
        changed.write_text("".join(p + "\n" for p in paths), encoding="utf-8", newline="\n")
        log = root / "cargo.log"
        env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith(("NUCLEOS_", "GIT_", "BASH_FUNC_"))
        }
        env.update(
            FAKE_LOG=log.as_posix(),
            GIT_CEILING_DIRECTORIES=str(root),
            NUCLEOS_GATE_PATHS_FILE=changed.as_posix(),
            NUCLEOS_HEAVY="0",
            NUCLEOS_HEAVY_MAIN=(root / "main").as_posix(),
            NUCLEOS_BUILD_SLOTS="0",
            NUCLEOS_DEV_HOME=(root / "home").as_posix(),
            TMPDIR=(root / "tmp").as_posix(),
        )
        done = subprocess.run(
            [posix_bash(), "-c", FAKES, "bash", *args],
            cwd=repo,
            env=env,
            capture_output=True,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=120,
        )
        out = done.stdout + done.stderr
        if done.returncode != 0:
            raise AssertionError(f"gate-diff.sh exit {done.returncode}:\n{out}")
        lines = lambda path: path.read_text(encoding="utf-8").splitlines() if path.exists() else []
        return out, lines(log), lines(checks)


class DocsOnly(unittest.TestCase):
    def test_a_module_map_only_change_selects_no_crate_but_keeps_the_map_check(self):
        docs = ["core/AGENTS.md", "core/MODULE_MAP.md", "core/MODULE_MAP_SUMMARY.md"]
        out, _, _ = gate_diff(docs, "--dry-run")
        self.assertIn("gate-diff: core crates: none\n", out)
        self.assertIn("gate-diff: would run: core shell hooks\n", out)

        # The whole path, core only: the crate list reaches gates.sh, which checks and builds nothing.
        out, cargo, checks = gate_diff(["core/MODULE_MAP.md"], "--only", "core")
        self.assertIn("all gates green", out)
        self.assertIn("check_invariants.py", checks)
        self.assertEqual(cargo, [], out)

    def test_a_module_map_plus_one_crate_change_selects_that_crate_only(self):
        out, _, _ = gate_diff(["core/MODULE_MAP.md", "core/src/cli.rs"], "--dry-run")
        self.assertIn("gate-diff: core crates: nucleos-daemon\n", out)


DAEMON = "nucleos-daemon"
HTTP = "nucleos-http " + DAEMON
APP = "nucleos-app " + HTTP
CORE = "nucleos-core " + APP


class Narrowing(unittest.TestCase):
    def assert_crates(self, path, crates):
        with self.subTest(path=path):
            out, _, _ = gate_diff([path], "--dry-run")
            self.assertIn(f"gate-diff: core crates: {crates}\n", out)

    def test_a_root_above_lib_gates_its_crate_and_those_above(self):
        self.assert_crates("core/src/app.rs", APP)
        self.assert_crates("core/src/http_lib.rs", HTTP)
        self.assert_crates("core/src/main.rs", DAEMON)

    def test_a_file_with_a_proven_reader_gates_from_that_crate_up(self):
        for path in (
            "core/assets/agents/reviewer.md",
            "core/assets/autopilot/graph.yaml",
            "core/assets/nucleos-dev/dispatch.md",
            "core/assets/nucleos-dev/scripts/check.py",
            "core/hooks/ask_daemon.py",
            "core/hooks/stop_timer.py",
            "core/hooks/devtime_session.py",
            "core/tests/vectors/capacity_auto.json",
        ):
            self.assert_crates(path, CORE)

    def test_lib_manifests_lockfile_migrations_and_unread_files_gate_every_crate(self):
        for path in (
            "core/src/lib.rs",
            "Cargo.toml",
            "Cargo.lock",
            "core/Cargo.toml",
            "core/crates/nucleos-base/Cargo.toml",
            "core/migrations/0001_init.sql",
            "core/assets/unread.txt",
            "core/hooks/test_ask_daemon.py",
            "core/tests/vectors/unread.json",
        ):
            with self.subTest(path=path):
                out, _, _ = gate_diff([path], "--dry-run")
                self.assertIn("gate-diff: core crates: all four (", out)


class Broker(unittest.TestCase):
    def test_a_heavy_lineage_only_change_selects_the_broker_target(self):
        out, _, _ = gate_diff(["scripts/heavy_lineage.py"], "--dry-run")
        self.assertIn("gate-diff: would run: broker\n", out)


if __name__ == "__main__":
    unittest.main()
