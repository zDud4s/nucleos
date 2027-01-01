"""Only the current broker version writes the shared derived state (heavy_broker_mark)."""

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

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))

import heavy_broker_mark as mark  # noqa: E402
import heavy_cost  # noqa: E402
import heavy_lane_state  # noqa: E402


def set_marker(directory: Path, stamp: str) -> None:
    (directory / mark.MARKER_FILE).write_text(json.dumps({"stamp": stamp}), encoding="utf-8")


def marker(directory: Path) -> str:
    return json.loads((directory / mark.MARKER_FILE).read_text(encoding="utf-8"))["stamp"]


class WriterTest(unittest.TestCase):
    def setUp(self) -> None:
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.dir = Path(tmp.name)

    def beat(self) -> None:
        heavy_lane_state.beat(self.dir, capacity=lambda: 4, records=lambda sub: [], force=True)

    def costs(self) -> None:
        (self.dir / "log.jsonl").write_text("{}\n", encoding="utf-8")
        heavy_cost.rebuild_costs(self.dir)

    def written(self) -> list[bool]:
        self.beat()
        self.costs()
        return [(self.dir / n).exists() for n in ("lanes.json", "lane_trees.json", "costs.json")]

    def test_no_marker_writes(self) -> None:
        self.assertEqual(self.written(), [True, True, True])

    def test_unreadable_marker_writes(self) -> None:
        (self.dir / mark.MARKER_FILE).write_text("{", encoding="utf-8")
        self.assertEqual(self.written(), [True, True, True])

    def test_superseded_version_writes_nothing_derived(self) -> None:
        set_marker(self.dir, "newer")
        with mock.patch.object(mark, "own_stamp", lambda: "older"):
            self.assertEqual(self.written(), [False, False, False])

    def test_current_version_writes(self) -> None:
        set_marker(self.dir, "newer")
        with mock.patch.object(mark, "own_stamp", lambda: "newer"):
            self.assertEqual(self.written(), [True, True, True])


class ProcessTest(unittest.TestCase):
    """The real broker, forwarded to a master that holds this checkout's scripts."""

    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.repo = self.tmp / "repo"
        scripts = self.repo / "scripts"
        scripts.mkdir(parents=True)
        for src in SCRIPTS.glob("heavy*.py"):
            shutil.copy(src, scripts / src.name)
        for args in (("init", "-q", "-b", "master"), ("add", "scripts"),
                     ("-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "-m", "x")):
            subprocess.run(["git", "-C", str(self.repo), *args], check=True, capture_output=True)
        self.state = self.tmp / ".nucleos" / "heavy"
        self.state.mkdir(parents=True)
        self.dev = self.tmp / "dev"

    def run_script(self, script: Path, *argv: str, **extra: str) -> None:
        env = {k: v for k, v in os.environ.items() if not k.startswith("NUCLEOS_HEAVY")}
        env.update(NUCLEOS_DEV_HOME=str(self.dev), HOME=str(self.tmp),
                   USERPROFILE=str(self.tmp))
        env.update(extra)
        r = subprocess.run([sys.executable, str(script), *argv], cwd=self.repo, env=env,
                           capture_output=True, text=True, timeout=60)
        self.assertEqual(r.returncode, 0, r.stderr)

    def version(self) -> Path:
        [d] = [d for d in (self.dev / "run" / "broker").iterdir() if not d.name.startswith(".")]
        return d

    def test_forwarded_run_claims_the_marker(self) -> None:
        set_marker(self.state, "older")
        self.run_script(self.repo / "scripts" / "heavy.py", "status", "--json")
        self.assertEqual(marker(self.state), self.version().name)

    def test_direct_staged_child_does_not_claim(self) -> None:
        self.run_script(self.repo / "scripts" / "heavy.py", "status", "--json")
        set_marker(self.state, "newer")
        self.run_script(self.version() / "heavy.py", "status", "--json")
        self.assertEqual(marker(self.state), "newer")

    def test_checkout_copy_keeps_its_records_but_not_the_lanes(self) -> None:
        """A superseded copy still runs and still writes its own per-process records."""
        set_marker(self.state, "newer")
        seen = self.tmp / "held.txt"
        # Counts the worktree locks from inside the held session: a per-process record that
        # a superseded broker must keep writing.
        probe = ("import os, pathlib; pathlib.Path(os.environ['SEEN']).write_text("
                 "str(len(list(pathlib.Path(os.environ['HELD']).glob('*.lock')))))")
        fake = self.tmp / "fake"
        fake.mkdir()
        (fake / "probe.py").write_text(probe, encoding="utf-8")
        self.run_script(self.repo / "scripts" / "heavy.py", "hold-worktree", "--",
                        sys.executable, str(fake / "probe.py"),
                        NUCLEOS_HEAVY_DIR=str(self.state), NUCLEOS_HEAVY_LOCAL="1",
                        SEEN=str(seen), HELD=str(self.state / "wt"))
        self.assertGreaterEqual(int(seen.read_text(encoding="utf-8")), 1,
                                "the held session wrote its worktree lock")
        self.assertEqual(marker(self.state), "newer")
        self.assertFalse((self.state / "lanes.json").exists())


if __name__ == "__main__":
    unittest.main()
