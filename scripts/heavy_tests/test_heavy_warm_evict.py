"""Warm-dir eviction (scripts/heavy_warm_evict.py). Everything runs on temp dirs with an injected
liveness and free-space function: nothing here may touch this machine's real warm dirs."""

import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

sys.path.insert(0, str(Path(__file__).resolve().parent.parent))
import heavy_warm_evict as we  # noqa: E402

HOUR = 3600.0
NOW = 1_000_000_000.0
DEAD = 999_999_999


def _cfg(**kw):
    cfg = {k: v for k, v in we.DEFAULTS.items()}
    cfg["enabled"] = True
    cfg.update(kw)
    return cfg


class WarmEvictBase(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.home = Path(tmp.name) / "home"
        self.state = Path(tmp.name) / "state"
        self.state.mkdir()
        self.lines: list[str] = []
        self.alive_pids: set[int] = set()

    def alive(self, pid, ctime=None):
        return pid in self.alive_pids

    def mk(self, wt_id, idle_s=0.0, size=10, project="proj", marker=".last_used"):
        d = self.home / "warm" / project / wt_id
        d.mkdir(parents=True, exist_ok=True)
        (d / "target").mkdir(exist_ok=True)
        (d / "target" / "blob").write_bytes(b"x" * size)
        if marker == ".last_used":
            (d / ".last_used").write_text(str(int((NOW - idle_s) * 1000)))
        elif marker:
            (d / marker).write_text("C:/wt")
        return d

    def run_pass(self, cfg=None, floor=False, free=None):
        return we.run_pass([self.home], cfg or _cfg(), self.state, alive=self.alive,
                           free_fn=free, now=NOW, floor=floor, log=self.lines.append)


def wid(n: int) -> str:
    return f"{n:016x}"


class IdleAndCaps(WarmEvictBase):
    def test_idle_dir_is_evicted_fresh_one_kept(self):
        old = self.mk(wid(1), idle_s=3 * HOUR)
        new = self.mk(wid(2), idle_s=0.5 * HOUR)
        self.assertEqual(self.run_pass(), 1)
        self.assertFalse(old.exists())
        self.assertTrue(new.exists())
        row = json.loads(self.lines[0])
        self.assertEqual(row["reason"], "idle")
        self.assertGreaterEqual(row["bytes"], 10)
        self.assertEqual(Path(row["path"]), old)

    def test_shared_and_unmarked_and_odd_names_are_never_touched(self):
        shared = self.mk("shared", idle_s=99 * HOUR, marker=".last_used")
        bare = self.mk(wid(3), idle_s=99 * HOUR, marker=None)
        odd = self.mk("not-a-wt-id-at-all", idle_s=99 * HOUR)
        self.assertEqual(self.run_pass(), 0)
        for d in (shared, bare, odd):
            self.assertTrue(d.exists(), d)

    def test_worktree_marker_alone_qualifies(self):
        d = self.mk(wid(4), marker=".worktree")
        os.utime(d / ".worktree", (NOW - 5 * HOUR, NOW - 5 * HOUR))
        self.assertEqual(self.run_pass(), 1)
        self.assertFalse(d.exists())

    def test_count_cap_evicts_lru_first(self):
        dirs = [self.mk(wid(i), idle_s=60.0 * (10 - i)) for i in range(1, 6)]  # 1 is oldest
        self.assertEqual(self.run_pass(_cfg(max_dirs=3)), 2)
        self.assertEqual([d.exists() for d in dirs], [False, False, True, True, True])
        self.assertEqual(json.loads(self.lines[0])["reason"], "count cap")

    def test_size_cap_evicts_lru_until_under(self):
        a = self.mk(wid(1), idle_s=300, size=4096)
        b = self.mk(wid(2), idle_s=200, size=4096)
        c = self.mk(wid(3), idle_s=100, size=4096)
        cap_gb = 9000 / we.GB  # room for two of the three
        self.assertEqual(self.run_pass(_cfg(max_gb=cap_gb)), 1)
        self.assertFalse(a.exists())
        self.assertTrue(b.exists() and c.exists())
        self.assertEqual(json.loads(self.lines[0])["reason"], "size cap")


class NeverWhileInUse(WarmEvictBase):
    def test_live_held_pid_protects_dead_one_does_not(self):
        live = self.mk(wid(1), idle_s=9 * HOUR)
        dead = self.mk(wid(2), idle_s=9 * HOUR)
        (live / ".held").write_text(str(os.getpid()))
        (dead / ".held").write_text(str(DEAD))
        self.alive_pids.add(os.getpid())
        self.assertEqual(self.run_pass(), 1)
        self.assertTrue(live.exists())
        self.assertFalse(dead.exists())

    def test_garbage_held_counts_as_held(self):
        d = self.mk(wid(1), idle_s=9 * HOUR)
        (d / ".held").write_text("not a pid")
        self.assertEqual(self.run_pass(), 0)
        self.assertTrue(d.exists())

    def test_live_broker_record_pointing_in_protects(self):
        d = self.mk(wid(1), idle_s=9 * HOUR)
        other = self.mk(wid(2), idle_s=9 * HOUR)
        held = self.state / "held"
        held.mkdir()
        rec = {"pid": 4242, "worktree": "C:/elsewhere", "argv": ["cargo", "test", "--target-dir", str(d / "target")]}
        (held / "4242").write_text(json.dumps(rec))
        dead_rec = {"pid": DEAD, "worktree": str(other)}
        (held / str(DEAD)).write_text(json.dumps(dead_rec))
        self.alive_pids.add(4242)
        self.assertEqual(self.run_pass(), 1)
        self.assertTrue(d.exists())
        self.assertFalse(other.exists())

    def test_own_env_pointing_in_protects(self):
        d = self.mk(wid(1), idle_s=9 * HOUR)
        with mock.patch.dict(os.environ, {"NUCLEOS_TARGET_DIR": str(d / "target")}):
            self.assertEqual(self.run_pass(), 0)
        self.assertTrue(d.exists())

    def test_failed_rename_means_in_use(self):
        d = self.mk(wid(1), idle_s=9 * HOUR)
        with mock.patch("heavy_warm_evict.os.rename", side_effect=OSError("busy")):
            self.assertEqual(self.run_pass(), 0)
        self.assertTrue(d.exists())

    def test_held_appearing_after_rename_restores_the_dir(self):
        d = self.mk(wid(1), idle_s=9 * HOUR)
        real = os.rename

        def rename_then_hold(src, dst):
            real(src, dst)
            if ".evicting-" in str(dst):
                Path(dst, ".held").write_text(str(os.getpid()))

        self.alive_pids.add(os.getpid())
        with mock.patch("heavy_warm_evict.os.rename", side_effect=rename_then_hold):
            self.assertEqual(self.run_pass(), 0)
        self.assertTrue(d.exists())

    def test_leftover_evicting_dirs_are_cleaned_unless_owner_alive(self):
        proj = self.home / "warm" / "proj"
        gone = proj / f"{wid(7)}.evicting-{DEAD}"
        busy = proj / f"{wid(8)}.evicting-4242"
        for d in (gone, busy):
            d.mkdir(parents=True)
            (d / "f").write_bytes(b"x")
        self.alive_pids.add(4242)
        self.run_pass()
        self.assertFalse(gone.exists())
        self.assertTrue(busy.exists())


class Links(WarmEvictBase):
    def test_symlink_inside_is_unlinked_not_followed(self):
        outside = Path(self.home).parent / "outside"
        outside.mkdir()
        (outside / "keep.txt").write_text("keep")
        d = self.mk(wid(1), idle_s=9 * HOUR)
        try:
            os.symlink(outside, d / "link", target_is_directory=True)
        except (OSError, NotImplementedError):
            self.skipTest("cannot create symlinks here")
        self.assertEqual(self.run_pass(), 1)
        self.assertFalse(d.exists())
        self.assertTrue((outside / "keep.txt").exists())

    def test_symlinked_wt_dir_is_ignored(self):
        outside = Path(self.home).parent / "outside2"
        outside.mkdir()
        (outside / ".last_used").write_text("0")
        proj = self.home / "warm" / "proj"
        proj.mkdir(parents=True)
        try:
            os.symlink(outside, proj / wid(1), target_is_directory=True)
        except (OSError, NotImplementedError):
            self.skipTest("cannot create symlinks here")
        self.assertEqual(self.run_pass(), 0)
        self.assertTrue((outside / ".last_used").exists())


class DiskFloor(WarmEvictBase):
    def test_floor_evicts_lru_until_above_and_respects_min_age_and_held(self):
        gb = we.GB
        dirs = [self.mk(wid(i), idle_s=HOUR * (10 - i) / 10) for i in range(1, 6)]  # 1 oldest, all < 1 h
        fresh = self.mk(wid(9), idle_s=10)  # inside the min-age window
        (dirs[0] / ".held").write_text(str(os.getpid()))
        self.alive_pids.add(os.getpid())
        free = {"v": 30 * gb}

        def free_fn(path):
            # Each deletion frees 5 GB.
            gone = sum(1 for d in dirs[1:] if not d.exists())
            return free["v"] + gone * 5 * gb

        n = self.run_pass(_cfg(floor_gb=40), floor=True, free=free_fn)
        self.assertEqual(n, 2)  # 30 + 2*5 = 40: stops once at the floor
        self.assertTrue(dirs[0].exists())  # held
        self.assertFalse(dirs[1].exists() or dirs[2].exists())
        self.assertTrue(dirs[3].exists() and dirs[4].exists() and fresh.exists())
        self.assertEqual(json.loads(self.lines[0])["reason"], "disk floor")

    def test_floor_ignores_idle_caps_when_space_is_fine(self):
        d = self.mk(wid(1), idle_s=99 * HOUR)
        self.assertEqual(self.run_pass(_cfg(floor_gb=1), floor=True, free=lambda p: 500 * we.GB), 0)
        self.assertTrue(d.exists())

    def test_floor_pass_is_fail_open_and_obeys_disabled(self):
        d = self.mk(wid(1), idle_s=99 * HOUR)
        env = {"NUCLEOS_WARM_HOME": str(self.home), "NUCLEOS_HEAVY_WARM_EVICT": "0"}
        with mock.patch.dict(os.environ, env):
            self.assertEqual(we.floor_pass(self.state, self.home, self.alive,
                                           free_fn=lambda p: 0, now=NOW), 0)
        self.assertTrue(d.exists())
        env["NUCLEOS_HEAVY_WARM_EVICT"] = "1"
        with mock.patch.dict(os.environ, env):
            def boom(p):
                raise OSError("no disk")
            self.assertEqual(we.floor_pass(self.state, self.home, self.alive, free_fn=boom, now=NOW), 0)
        self.assertTrue(d.exists())


class ConfigAndThrottle(WarmEvictBase):
    def test_file_beats_env_beats_default(self):
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_WARM_IDLE_S": "100", "NUCLEOS_HEAVY_WARM_MAX_DIRS": "5"}):
            (self.state / "config.json").write_text(json.dumps({"warm_idle_s": 50, "warm_max_gb": "junk"}))
            cfg = we.load_config(self.state)
        self.assertEqual(cfg["idle_s"], 50.0)
        self.assertEqual(cfg["max_dirs"], 5.0)
        self.assertEqual(cfg["max_gb"], 30.0)
        self.assertEqual(cfg["floor_gb"], 40.0)

    def test_disabled_by_config_and_under_local_unless_opted_in(self):
        (self.state / "config.json").write_text(json.dumps({"warm_evict": False}))
        self.assertFalse(we.load_config(self.state)["enabled"])
        (self.state / "config.json").write_text("{}")
        with mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_LOCAL": "1"}):
            os.environ.pop("NUCLEOS_HEAVY_WARM_EVICT", None)
            self.assertFalse(we.load_config(self.state)["enabled"])
            os.environ["NUCLEOS_HEAVY_WARM_EVICT"] = "1"
            self.assertTrue(we.load_config(self.state)["enabled"])

    def test_homes_env_wins_when_absolute_else_dev_and_user(self):
        with mock.patch.dict(os.environ, {"NUCLEOS_WARM_HOME": str(self.home)}):
            self.assertEqual(we.homes("D:/dev"), [self.home])
        with mock.patch.dict(os.environ, {"NUCLEOS_WARM_HOME": "relative/dir"}):
            self.assertEqual(we.homes(self.home), [self.home, Path.home() / ".nucleos"])

    def test_spawn_is_throttled(self):
        calls = []
        env = {"NUCLEOS_HEAVY_WARM_EVICT": "1"}
        with mock.patch.dict(os.environ, env):
            self.assertTrue(we.maybe_spawn_pass(self.state, self.home, now=NOW, spawn=lambda *a: calls.append(a)))
            stamp = self.state / we.STAMP
            os.utime(stamp, (NOW, NOW))
            self.assertFalse(we.maybe_spawn_pass(self.state, self.home, now=NOW + 60,
                                                 spawn=lambda *a: calls.append(a)))
            self.assertTrue(we.maybe_spawn_pass(self.state, self.home, now=NOW + 700,
                                                spawn=lambda *a: calls.append(a)))
        self.assertEqual(len(calls), 2)


if __name__ == "__main__":
    unittest.main()
