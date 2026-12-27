#!/usr/bin/env python3
"""Cover the test tiers: `scripts/test_tiers.py`, the slow set and gates.sh's tier choice.

Nothing compiles: the gates.sh cases source it (it returns before its gate groups when sourced).

Run:  python scripts/tests/test_test_tiers.py
"""
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPTS = Path(__file__).resolve().parent.parent
REPO = SCRIPTS.parent
sys.path.insert(0, str(SCRIPTS))
import test_tiers as tt  # noqa: E402

GATES = SCRIPTS / "gates.sh"


def posix_bash() -> str:
    """Git's bash on Windows (never WSL's); `GIT_BASH` overrides the search."""
    if os.environ.get("GIT_BASH"):
        return os.environ["GIT_BASH"]
    if os.name != "nt":
        return shutil.which("bash") or "bash"
    git = shutil.which("git")
    here = Path(git).resolve().parent if git else Path("C:/Program Files/Git/cmd")
    for folder in (here.parent, here.parent.parent, Path("C:/Program Files/Git")):
        if (folder / "bin" / "bash.exe").is_file():
            return str(folder / "bin" / "bash.exe")
    raise RuntimeError("Git bash not found; set GIT_BASH")


def bash(script: str, **env) -> str:
    """Sources gates.sh in an empty non-git directory and runs `script`."""
    base = {k: v for k, v in os.environ.items() if not k.startswith(("NUCLEOS_GATE_", "GIT_DIR", "GIT_WORK_TREE"))}
    with tempfile.TemporaryDirectory() as work:
        done = subprocess.run(
            [posix_bash(), "-c", 'source "$1" || exit 2\n' + script, "t", GATES.as_posix()],
            cwd=work, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            env=dict(base, NUCLEOS_DEV_HOME=work, **env), timeout=120,
        )
    out = done.stdout.decode("utf-8", errors="replace").replace("\r\n", "\n")
    assert done.returncode == 0, out
    return out


class Parsing(unittest.TestCase):
    def test_budget(self):
        self.assertEqual(tt.parse_budget("budget_secs = 15\n"), 15.0)
        for bad in ("budget_secs = 0\n", 'budget_secs = "15"\n', "budget_secs = true\n"):
            with self.assertRaises(ValueError):
                tt.parse_budget(bad)

    def test_slow_set_and_medians(self):
        text = ("#    22.3  a::t\n[profile.fast]\ndefault-filter = '''\nnot (\n"
                "  test(/^m::n::/)\n| test(=a::t)\n)\n'''\n#    1.0  after::table\n")
        self.assertEqual(tt.parse_slow_set(text), (["a::t"], ["m::n"]))
        self.assertEqual(tt.parse_medians(text), {"a::t": 22.3})

    def test_durations_read_nextest_lines(self):
        out = ("        PASS [   0.332s] (1/3) nucleos-core a::quick\n"
               "        PASS [  20.500s] (  2/100) nucleos-core a::slow\n"
               " TRY 1 FAIL [  30.000s] (3/3) nucleos-core a::retried\n"
               " TRY 2 PASS [  16.000s] (3/3) nucleos-core a::retried\n"
               "        LEAK [  17.000s] nucleos-daemon::bin/d b::leaky\n"
               "        SLOW [> 60.000s] (1/3) nucleos-core a::still_running\n"
               "\x1b[32;1m        PASS\x1b[0m [  18.000s] nucleos-core a::coloured\n")
        self.assertEqual(tt.durations(out), {
            "nucleos-core a::quick": 0.332, "nucleos-core a::slow": 20.5,
            "nucleos-core a::retried": 16.0, "nucleos-daemon::bin/d b::leaky": 17.0,
            "nucleos-core a::coloured": 18.0,
        })

    def test_over_budget_is_strict_and_slowest_first(self):
        times = {"x a": 15.0, "x b": 16.0, "x c": 40.0}
        slow = tt.over_budget(times, 15.0)
        self.assertEqual(slow, [("x c", 40.0), ("x b", 16.0)])
        self.assertEqual(tt.report([], 15.0), [])
        self.assertIn("2 fast-tier test(s)", tt.report(slow, 15.0)[0])
        self.assertIn("and 1 more", tt.report(slow, 15.0, limit=1)[-1])


class SlowSet(unittest.TestCase):
    """The committed list: it parses, names tests that exist, and matches its median table."""

    @classmethod
    def setUpClass(cls):
        text = tt.NEXTEST_TOML.read_text(encoding="utf-8")
        cls.exact, cls.modules = tt.parse_slow_set(text)
        cls.medians = tt.parse_medians(text)
        cls.sources = "\n".join(p.read_text(encoding="utf-8", errors="replace")
                                for p in (REPO / "core").rglob("*.rs") if "target" not in p.parts)

    def test_budget_file_parses(self):
        self.assertGreater(tt.parse_budget(tt.TIERS_TOML.read_text(encoding="utf-8")), 0)

    def test_every_listed_test_exists(self):
        names = set(re.findall(r"\bfn ([A-Za-z0-9_]+)", self.sources))
        self.assertTrue(self.exact)
        self.assertEqual([t for t in self.exact if t.rsplit("::", 1)[-1] not in names], [])

    def test_every_listed_module_exists(self):
        self.assertTrue(self.modules)
        for module in self.modules:
            name = module.rsplit("::", 1)[-1]
            self.assertRegex(self.sources, rf"\bmod {name}\b")

    def test_median_table_matches_the_filter(self):
        self.assertEqual(len(self.exact), len(set(self.exact)))
        self.assertEqual(sorted(self.medians), sorted(self.exact))


class TierChoice(unittest.TestCase):
    def pick(self, toplevel: str, **env) -> str:
        return bash(f'gate_pick_tier "{toplevel}"', **env).strip()

    def test_order(self):
        self.assertEqual(self.pick("/x/y", NUCLEOS_GATE_BRANCH="tree/a/b"), "fast")
        self.assertEqual(self.pick("/x/y", NUCLEOS_GATE_BRANCH="master"), "all")
        self.assertEqual(self.pick("/x/y"), "all")
        self.assertEqual(self.pick("/x/y", NUCLEOS_GATE_TIER="fast"), "fast")
        self.assertEqual(self.pick("/x/y", NUCLEOS_GATE_TIER="all", NUCLEOS_GATE_BRANCH="tree/a/b"), "all")
        self.assertEqual(self.pick("/x/y", NUCLEOS_GATE_TIER="quick", NUCLEOS_GATE_BRANCH="tree/a/b"), "all")
        for checkout in ("/h/.nucleos/worktrees/postgate-1", "/h/.nucleos-trees/p/integration-1"):
            self.assertEqual(self.pick(checkout, NUCLEOS_GATE_TIER="fast"), "all")

    def test_fast_tier_is_in_the_cargo_argv(self):
        script = ('run() { local label="$1"; shift 2; echo "STEP|$label|$*"; }\n'
                  "gate_args=(--target-dir /t); gate_pkgs=(-p nucleos-core); gate_tt=()\n"
                  "gate_tier=$TIER; gate_core_tests nextest")
        self.assertIn(" -Pfast", bash(script, TIER="fast"))
        self.assertNotIn("-Pfast", bash(script, TIER="all"))


if __name__ == "__main__":
    unittest.main()
