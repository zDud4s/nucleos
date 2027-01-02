#!/usr/bin/env python3
"""Cover the gate target dirs and verdicts of spec gates-sob-carga:

- G7 `scripts/gate_seed.py`: seeding a cold gate target dir from master's warm dir or a sibling.
- G4 `scripts/gates.sh` `gate_build_args`: a tree branch names no `--target-dir`, so heavy.py
  leases it a pool slot (TargetPoolTests, under a POSIX bash; `GIT_BASH` overrides the search).
- G6 `scripts/heavy_cache.py`: a red verdict stored per source state and replayed
  (RedVerdictTests; the broker gate runs that class alone).

Fake donor trees and temp repos only; nothing is built.

Run:  python scripts/test-gate-seed.py [TestClass]
"""
import importlib.util
import io
import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE))
sys.path.insert(0, str(HERE / "heavy_tests"))
import gate_seed  # noqa: E402
import heavy_cache as hc  # noqa: E402
import test_heavy_fingerprint as fp  # noqa: E402

_spec = importlib.util.spec_from_file_location("gates_summary", HERE / "test-gates-summary.py")
_summary = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(_summary)  # only defines helpers; its tests run under __main__ only

OLD = 3600.0  # an hour: past the busy window, inside the staleness one


def touch(path, age=OLD, text="x"):
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(text)
    t = time.time() - age
    os.utime(path, (t, t))


def make_donor(warm, name, age=OLD):
    target = warm / name / "target"
    d = target / "debug"
    touch(d / ".fingerprint" / "serde-aaaa" / "lib-serde", age)
    touch(d / ".fingerprint" / "nucleos-core-bbbb" / "lib-nucleos-core", age)
    touch(d / "build" / "serde-aaaa" / "output", age, f"cargo:rustc-link-search=native={target}\\debug\\build\\x\\out\n")
    touch(d / "build" / "serde-aaaa" / "root-output", age, f"{str(target).replace(chr(92), '/')}/debug/build/x/out")
    touch(d / "build" / "nucleos-daemon-cccc" / "output", age)
    touch(d / "deps" / "libserde-aaaa.rlib", age, "rlib")
    touch(d / "deps" / "libnucleos_core-dddd.rlib", age)
    touch(d / "deps" / "nucleos_app-eeee.exe", age)
    touch(d / "deps" / "nucleos-core-ffff.exe", age)
    return target


def make_check_donor(root, name, age=OLD):
    """A donor whose registry deps are rmeta-only, as a check or clippy run leaves them."""
    target = root / name / "target"
    d = target / "debug"
    touch(d / ".fingerprint" / "serde-aaaa" / "lib-serde", age)
    touch(d / "deps" / "libserde-aaaa.rmeta", age, "rmeta")
    return target


class SeedTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.warm = Path(self._tmp.name) / "warm"
        self.target = self.warm / "me" / "target"
        self.pools = Path(self._tmp.name) / "devhome"
        self.pools.mkdir()
        self.env = {"NUCLEOS_HEAVY_TD_ROOT": str(self.pools)}

    def tearDown(self):
        self._tmp.cleanup()

    def run_main(self, env=None, kind="build"):
        e = dict(self.env, **(env or {}))
        return gate_seed.main(["gate_seed.py", str(self.target), kind], env=e)

    def test_workspace_crates_excluded_registry_copied(self):
        make_donor(self.warm, "donor")
        self.assertEqual(self.run_main(), 0)
        d = self.target / "debug"
        self.assertTrue((d / ".fingerprint" / "serde-aaaa" / "lib-serde").is_file())
        self.assertTrue((d / "build" / "serde-aaaa" / "output").is_file())
        self.assertTrue((d / "deps" / "libserde-aaaa.rlib").is_file())
        self.assertFalse((d / ".fingerprint" / "nucleos-core-bbbb").exists())
        self.assertFalse((d / "build" / "nucleos-daemon-cccc").exists())
        left = sorted(p.name for p in (d / "deps").iterdir())
        self.assertEqual(left, ["libserde-aaaa.rlib"])
        self.assertFalse((self.target / "debug.seeding").exists())
        self.assertFalse((self.warm / "me" / ".target.seed.lock").exists())

    def test_busy_donor_skipped(self):
        make_donor(self.warm, "donor", age=5)
        self.run_main()
        self.assertFalse((self.target / "debug").exists())

    def test_stale_donor_skipped(self):
        make_donor(self.warm, "donor", age=4 * 86400)
        self.run_main()
        self.assertFalse((self.target / "debug").exists())

    def test_warm_target_untouched(self):
        make_donor(self.warm, "donor")
        marker = self.target / "debug" / "mine"
        touch(marker)
        self.run_main()
        self.assertEqual(sorted(p.name for p in (self.target / "debug").iterdir()), ["mine"])

    def test_disable_flag(self):
        make_donor(self.warm, "donor")
        self.run_main({"NUCLEOS_GATE_SEED": "0"})
        self.assertFalse((self.target / "debug").exists())

    def test_paths_rewritten(self):
        donor = make_donor(self.warm, "donor")
        self.run_main()
        out = (self.target / "debug" / "build" / "serde-aaaa" / "output").read_text()
        self.assertNotIn(str(donor), out)
        self.assertIn(str(self.target), out)
        root = (self.target / "debug" / "build" / "serde-aaaa" / "root-output").read_text()
        self.assertNotIn("donor", root)
        # The donor itself is never modified, even through a hardlink.
        self.assertIn(str(donor), (donor / "debug" / "build" / "serde-aaaa" / "output").read_text())

    def test_most_recent_donor_wins(self):
        make_donor(self.warm, "older", age=7200)
        make_donor(self.warm, "newer", age=3600)
        self.assertEqual(gate_seed.find_donor(str(self.target), time.time(), ("build",), self.env), str(self.warm / "newer" / "target"))

    def test_held_lock_skips(self):
        make_donor(self.warm, "donor")
        (self.warm / "me").mkdir(parents=True)
        (self.warm / "me" / ".target.seed.lock").mkdir()
        self.run_main()
        self.assertFalse((self.target / "debug").exists())


    def test_donor_chosen_per_kind(self):
        make_donor(self.warm, "build-donor", age=7200)
        make_check_donor(self.warm, "check-donor", age=3600)  # more recent, but rmeta-only
        now = time.time()

        def find(kinds):
            return gate_seed.find_donor(str(self.target), now, kinds, self.env)

        self.assertEqual(find(("check",)), str(self.warm / "check-donor" / "target"))
        self.assertEqual(find(("build",)), str(self.warm / "build-donor" / "target"))
        self.assertEqual(find(("test",)), str(self.warm / "build-donor" / "target"))

    def test_no_donor_covers_kind(self):
        make_donor(self.warm, "build-donor")
        self.assertIsNone(gate_seed.find_donor(str(self.target), time.time(), ("check",), self.env))

    def test_recent_busy_fingerprint_falls_back(self):
        make_donor(self.warm, "busy", age=5)
        make_donor(self.warm, "idle", age=7200)
        got = gate_seed.find_donor(str(self.target), time.time(), ("build",), self.env)
        self.assertEqual(got, str(self.warm / "idle" / "target"))

    def test_held_lock_file_is_busy(self):
        busy = make_donor(self.warm, "busy", age=3600)
        make_donor(self.warm, "idle", age=7200)
        lock = busy / "debug" / ".cargo-lock"
        lock.write_text("")
        with open(lock, "r+b") as f:
            if os.name == "nt":
                import msvcrt
                msvcrt.locking(f.fileno(), msvcrt.LK_NBLCK, 1)
            else:
                import fcntl
                fcntl.flock(f.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.assertTrue(gate_seed.lock_held(str(busy)))
            got = gate_seed.find_donor(str(self.target), time.time(), ("build",), self.env)
            self.assertEqual(got, str(self.warm / "idle" / "target"))
        self.assertFalse(gate_seed.lock_held(str(busy)))

    def test_pool_dir_is_a_donor(self):
        pool = make_donor(self.pools, "unused")
        pool_dir = self.pools / ".cargo-target-pool-0"
        pool.rename(pool_dir)
        self.run_main()
        self.assertTrue((self.target / "debug" / "deps" / "libserde-aaaa.rlib").is_file())
        out = (self.target / "debug" / "build" / "serde-aaaa" / "output").read_text()
        self.assertNotIn(str(pool_dir), out)

    def test_hardlinks_for_artifacts_copies_for_rewritten(self):
        donor = make_donor(self.warm, "donor")
        touch(donor / "debug" / "build" / "serde-aaaa" / "out" / "gen.rs", text="gen")
        touch(donor / "debug" / "build" / "serde-bbbb" / "build_script_build-bbbb.exe", text="bin")
        self.run_main()
        d, s = self.target / "debug", donor / "debug"

        def same(rel):
            return os.path.samefile(d / rel, s / rel)

        self.assertTrue(same("deps/libserde-aaaa.rlib"))
        self.assertFalse(same("build/serde-aaaa/out/gen.rs"))
        self.assertFalse(same("build/serde-bbbb/build_script_build-bbbb.exe"))
        self.assertFalse(same("build/serde-aaaa/output"))
        self.assertFalse(same(".fingerprint/serde-aaaa/lib-serde"))

    def test_summary_line(self):
        import contextlib
        import io
        make_donor(self.warm, "donor")
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            self.run_main()
        self.assertRegex(err.getvalue(), r"gates: seeded \d+ entries from .* \(kind=build, linked=\d+, copied=\d+ MB\)")


class MasterDonorTests(unittest.TestCase):
    """The master checkout's warm target dir is preferred over a more recent sibling."""

    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.warm = Path(self._tmp.name) / "warm"
        self.target = self.warm / "me" / "target"
        self.pools = Path(self._tmp.name) / "devhome"
        self.pools.mkdir()
        self.env = {"NUCLEOS_HEAVY_TD_ROOT": str(self.pools)}
        self.master = self.warm / gate_seed.warm_id("C:/Projects/Repo") / "target"

    def tearDown(self):
        self._tmp.cleanup()

    def find(self, kinds=("build",)):
        return gate_seed.find_donor(str(self.target), time.time(), kinds, self.env, master=str(self.master))

    def test_master_preferred_over_newer_sibling(self):
        make_donor(self.warm, self.master.parent.name, age=7200)
        make_donor(self.warm, "newer", age=3600)
        self.assertEqual(self.find(), str(self.master))

    def test_master_preference_off_keeps_the_most_recent(self):
        make_donor(self.warm, self.master.parent.name, age=7200)
        make_donor(self.warm, "newer", age=3600)
        self.env["NUCLEOS_GATES_SEED_TARGET_FROM_MASTER"] = "0"
        self.assertEqual(self.find(), str(self.warm / "newer" / "target"))

    def test_main_seeds_a_tree_target_from_the_master_warm_dir(self):
        make_donor(self.warm, self.master.parent.name, age=7200)
        make_donor(self.warm, "newer", age=3600)
        touch(self.master / "debug" / "deps" / "libmaster_only-1111.rlib", 7200)
        with mock.patch.object(gate_seed, "master_target", return_value=str(self.master)):
            gate_seed.main(["gate_seed.py", str(self.target), "build"], env=self.env)
        self.assertTrue((self.target / "debug" / "deps" / "libmaster_only-1111.rlib").is_file())

    def test_fallback_when_master_missing(self):
        make_donor(self.warm, "older", age=7200)
        make_donor(self.warm, "newer", age=3600)
        self.assertEqual(self.find(), str(self.warm / "newer" / "target"))

    def test_fallback_when_master_stale(self):
        make_donor(self.warm, self.master.parent.name, age=4 * 86400)
        make_donor(self.warm, "sibling", age=7200)
        self.assertEqual(self.find(), str(self.warm / "sibling" / "target"))

    def test_fallback_when_master_busy(self):
        make_donor(self.warm, self.master.parent.name, age=5)
        make_donor(self.warm, "sibling", age=7200)
        self.assertEqual(self.find(), str(self.warm / "sibling" / "target"))

    def test_fallback_when_master_lacks_kind(self):
        make_check_donor(self.warm, self.master.parent.name)  # rmeta-only: no build artifacts
        make_donor(self.warm, "sibling", age=7200)
        self.assertEqual(self.find(("build",)), str(self.warm / "sibling" / "target"))
        self.assertEqual(self.find(("check",)), str(self.master))

    def test_warm_id_is_lexical_and_case_insensitive(self):
        a = gate_seed.warm_id("C:/Projects/Repo")
        self.assertEqual(len(a), 16)
        for same in ("c:/projects/repo", "C:\\Projects\\Repo", "C:/Projects/Repo/", "//?/C:/Projects/Repo"):
            self.assertEqual(gate_seed.warm_id(same), a, same)
        self.assertNotEqual(gate_seed.warm_id("C:/Projects/Other"), a)

    def test_master_worktree_from_porcelain(self):
        text = ("worktree C:/Projects/Repo\nHEAD 1111\nbranch refs/heads/feature\n\n"
                "worktree C:/Projects/Repo/.wt/m\nHEAD 2222\nbranch refs/heads/master\n\n"
                "worktree C:/Projects/Repo/.wt/d\nHEAD 3333\ndetached\n")
        self.assertEqual(gate_seed.master_worktree(text), "C:/Projects/Repo/.wt/m")
        no_master = "worktree C:/Projects/Repo\nHEAD 1111\nbranch refs/heads/feature\n"
        self.assertEqual(gate_seed.master_worktree(no_master), "C:/Projects/Repo")
        self.assertIsNone(gate_seed.master_worktree(""))

    def test_master_target_fails_open_outside_a_repo(self):
        self.assertIsNone(gate_seed.master_target(str(self.target), cwd=str(self.pools)))


class NativePathTests(unittest.TestCase):
    def test_drive_path_converted(self):
        self.assertEqual(gate_seed.native_path("/c/Users/x", windows=True), "C:/Users/x")

    def test_bare_drive_converted(self):
        self.assertEqual(gate_seed.native_path("/c", windows=True), "C:/")

    def test_native_path_unchanged(self):
        self.assertEqual(gate_seed.native_path("C:/a", windows=True), "C:/a")

    def test_multi_letter_segment_unchanged(self):
        self.assertEqual(gate_seed.native_path("/usr/lib", windows=True), "/usr/lib")

    def test_not_windows_unchanged(self):
        self.assertEqual(gate_seed.native_path("/c/Users/x", windows=False), "/c/Users/x")


POOL_SCRIPT = r"""
source "$1"
gate_build_args check
echo "ARGS|${gate_args[*]-}"
"""


def pool_args(**env) -> str:
    """`gate_args` after the real gates.sh `gate_build_args` (sourced: no gate group runs)."""
    base = {k: v for k, v in os.environ.items()
            if not k.startswith(("NUCLEOS_GATE", "NUCLEOS_TARGET", "NUCLEOS_TREE"))}
    with tempfile.TemporaryDirectory() as work:
        done = subprocess.run(
            [_summary.BASH, "-c", POOL_SCRIPT, "t", _summary.GATES.as_posix()],
            cwd=work, stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
            env=dict(base, NUCLEOS_DEV_HOME=work, NUCLEOS_GATE_SEED="0",
                     NUCLEOS_TARGET_DIR="/warm/abc", **env),
            timeout=120,
        )
    out = done.stdout.decode("utf-8", errors="replace").replace("\r\n", "\n")
    assert done.returncode == 0, out
    return next(line[5:] for line in out.splitlines() if line.startswith("ARGS|"))


class TargetPoolTests(unittest.TestCase):
    """G4: tree gates take a heavy.py pool slot instead of `warm/<hash>`."""

    def test_tree_branch_names_no_target_dir(self):
        self.assertNotIn("--target-dir", pool_args(NUCLEOS_GATE_BRANCH="tree/x/y"))

    def test_tree_branch_keeps_jobs(self):
        self.assertEqual(pool_args(NUCLEOS_GATE_BRANCH="tree/x/y", NUCLEOS_GATE_JOBS="3"), "-j 3")

    def test_flag_off_keeps_warm_dir(self):
        for off in ("0", "false"):
            got = pool_args(NUCLEOS_GATE_BRANCH="tree/x/y", NUCLEOS_GATES_USE_TARGET_POOL=off)
            self.assertEqual(got, "--target-dir /warm/abc")

    def test_other_branches_keep_warm_dir(self):
        for branch in ("master", "spec/s", "fix/ticket-1"):
            self.assertEqual(pool_args(NUCLEOS_GATE_BRANCH=branch), "--target-dir /warm/abc")


RED_ARGV = ["cargo", "test", "-p", "x"]


class RedVerdictTests(unittest.TestCase):
    """G6: drives `heavy_cache.prepare` / `Plan.finish` directly (no broker, no cargo): the plan
    is what the broker consults before it queues anything, so "the plan hits" is "the run is
    skipped"."""

    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="heavy-red-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.state = self.tmp / "state"
        self.repo = fp.make_repo(self.tmp / "wt")
        self.env = {"PATH": "", "NUCLEOS_HEAVY_KNOWN_RED": "1"}  # what gates.sh exports

    def plan(self, env=None, argv=RED_ARGV):
        return hc.prepare(argv, self.state, str(self.repo), env or self.env,
                          io.StringIO(), io.StringIO())

    def fail(self, code: int = 1, env=None, **kw):
        plan = self.plan(env)
        self.assertIsNone(plan.hit)
        plan.finish(code, **kw)
        return plan

    def test_a_failure_is_stored_and_the_same_state_replays_it(self) -> None:
        plan = self.fail(1)
        self.assertTrue(plan.red_stored)
        again = self.plan()
        self.assertIsNotNone(again.hit)
        self.assertEqual(again.outcome, "hit_red")
        with self.assertRaises(SystemExit) as cm:
            again.replay()
        self.assertEqual(cm.exception.code, 1)
        self.assertIn("KNOWN RED", again.err.getvalue())

    def test_changing_the_source_misses(self) -> None:
        self.fail(1)
        (self.repo / "new.txt").write_text("changed\n", encoding="utf-8")
        self.assertIsNone(self.plan().hit)

    def test_flag_off_neither_stores_nor_replays(self) -> None:
        off = {**self.env, "NUCLEOS_GATES_SKIP_KNOWN_RED": "0"}
        self.assertFalse(self.fail(1, env=off).red_stored)
        self.assertIsNone(self.plan().hit)
        self.fail(1)
        self.assertIsNone(self.plan(off).hit)

    def test_outside_a_gate_neither_stores_nor_replays(self) -> None:
        plain = {"PATH": ""}  # no NUCLEOS_HEAVY_KNOWN_RED: failed-first narrowing keeps the rerun
        self.assertFalse(self.fail(1, env=plain).red_stored)
        self.assertIsNone(self.plan().hit)
        self.fail(1)
        self.assertIsNone(self.plan(plain).hit)

    def test_gates_sh_opts_its_runs_in(self) -> None:
        self.assertIn("export NUCLEOS_HEAVY_KNOWN_RED=1", _summary.GATES.read_text(encoding="utf-8"))

    def test_infra_signal_and_narrowed_failures_are_not_verdicts(self) -> None:
        for code in (75, 76, 124, 130, 137):
            self.assertFalse(self.fail(code).red_stored, code)
        self.assertFalse(self.fail(1, narrowed=True).red_stored)
        self.assertFalse(self.fail(1, interrupted=True).red_stored)
        self.assertIsNone(self.plan().hit)

    def test_force_and_the_final_gate_run_anyway(self) -> None:
        self.fail(1)
        self.assertIsNone(self.plan({**self.env, "NUCLEOS_HEAVY_FORCE": "1"}).hit)
        self.assertIsNone(self.plan({**self.env, "NUCLEOS_HEAVY_FULL": "1"}).hit)

    def test_a_later_green_retires_the_red(self) -> None:
        self.fail(1)
        self.plan({**self.env, "NUCLEOS_HEAVY_FORCE": "1"}).finish(0)
        hit = self.plan().hit
        self.assertIsNotNone(hit)
        self.assertEqual(hit["exit"], 0)

    def test_an_expired_red_misses(self) -> None:
        self.fail(1)
        old = hc.RED_TTL_S
        hc.RED_TTL_S = -1
        self.addCleanup(setattr, hc, "RED_TTL_S", old)
        self.assertIsNone(self.plan().hit)


if __name__ == "__main__":
    unittest.main()
