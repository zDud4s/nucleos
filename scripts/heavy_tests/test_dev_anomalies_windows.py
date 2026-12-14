"""dev_anomalies: window detectors D7 (branch_red_rate), D8 (tree_health), D9 (disk), plus the
`read_tree_nodes` / `dev_home` / `read_disk` helpers and the tick/replay wiring."""
from __future__ import annotations

import copy
import os
import sqlite3
import sys
import tempfile
import time
import unittest
from collections import namedtuple
from datetime import datetime, timezone
from pathlib import Path
from unittest import mock

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import dev_anomalies as da  # noqa: E402

NOW = 1_760_000_000.0
DAY = 86400.0
GB = 1024 ** 3
WT = "C:\\Projects\\nucleos\\.claude\\worktrees\\feat-x"
MASTER = "C:\\Projects\\nucleos"
Usage = namedtuple("Usage", "total used free")


def iso(t: float) -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%S+0000", time.gmtime(t))


def iso_utc(t: float) -> str:
    return datetime.fromtimestamp(t, timezone.utc).isoformat()


def grow(age_days: float, exit_code=0, worktree=WT, agent="agent-1", gate=True, argv=None, i=0) -> dict:
    """A log row `age_days` before NOW; a gate run by default."""
    if argv is None:
        argv = ["bash", "scripts/gates.sh", "shell"] if gate else ["cargo", "check", "-p", "core"]
    return {"ts": iso(NOW - age_days * DAY - i), "kind": "script" if gate else "cargo", "argv": argv,
            "worktree": worktree, "agent": agent, "exit": exit_code, "run_s": 120.0, "cpu_s": 100.0,
            "src_state": f"src{i:04d}" + "0" * 30, "full": False}


def gates(n_ok: int, n_red: int, age_days: float, **kw) -> list[dict]:
    rows = [grow(age_days, 0, i=i, **kw) for i in range(n_ok)]
    rows += [grow(age_days, 1, i=n_ok + i, **kw) for i in range(n_red)]
    return rows


def sig(state: dict, signal: str, series: str) -> dict:
    return state["signals"][f"{signal}|{series}"]


def of(alerts: list[dict], signal: str) -> list[dict]:
    return [a for a in alerts if a["signal"] == signal]


def tree(cur_closed, cur_failed, prev_closed, prev_failed) -> dict:
    return {"tree_nodes": {"cur": {"closed": cur_closed, "failed": cur_failed},
                           "prev": {"closed": prev_closed, "failed": prev_failed}}}


def make_db(path: str, cur: tuple[int, int], prev: tuple[int, int], now: float = NOW) -> None:
    """work_nodes with `cur`/`prev` = (closed, failed) in the last 7 d / the 7 d before."""
    conn = sqlite3.connect(path)
    conn.execute("CREATE TABLE work_nodes (id TEXT PRIMARY KEY, status TEXT, closed_at TEXT)")
    n = 0
    for (closed, failed), age in ((cur, 3 * DAY), (prev, 10 * DAY)):
        for k in range(closed):
            status = "failed" if k < failed else "done"
            conn.execute("INSERT INTO work_nodes VALUES (?,?,?)",
                         (f"n{n}", status, iso_utc(now - age - k * 60)))
            n += 1
    conn.commit()
    conn.close()


# ----------------------------------------------------------------------------- compact records

class WinRecordTests(unittest.TestCase):
    def test_records_are_compact_and_pruned_to_14_days(self):
        rows = [grow(20), grow(1, 1, worktree=WT), grow(2, 0, worktree=MASTER, gate=False, agent="leaf-9")]
        st, _ = da.evaluate(rows, None, NOW)
        win = st["win"]
        self.assertEqual(len(win), 2)
        for rec in win:
            for k in ("ts", "exit", "worktree", "agent", "gate", "offmaster"):
                self.assertIn(k, rec)
        by_agent = {r["agent"]: r for r in win}
        self.assertIs(by_agent["agent-1"]["gate"], True)
        self.assertIs(by_agent["agent-1"]["offmaster"], True)
        self.assertEqual(by_agent["agent-1"]["exit"], 1)
        self.assertIs(by_agent["leaf-9"]["gate"], False)
        self.assertIs(by_agent["leaf-9"]["offmaster"], False)

    def test_offmaster_markers(self):
        rows = [grow(1, worktree="C:\\Users\\x\\.nucleos-trees\\t1\\n2", agent="a-tree"),
                grow(1, worktree="/home/x/repo/.claude/worktrees/w", agent="a-wt"),
                grow(1, worktree=MASTER, agent="a-master")]
        st, _ = da.evaluate(rows, None, NOW)
        by_agent = {r["agent"]: r["offmaster"] for r in st["win"]}
        self.assertEqual(by_agent, {"a-tree": True, "a-wt": True, "a-master": False})


# ----------------------------------------------------------------------------- D7

class BranchRedRateTests(unittest.TestCase):
    def prev_ok(self, n_red=1, n_ok=9):
        return gates(n_ok, n_red, 10)

    def test_firing_on_rise(self):
        rows = self.prev_ok() + gates(5, 5, 2)          # 10% -> 50%
        st, alerts = da.evaluate(rows, None, NOW)
        s = sig(st, "branch_red_rate", "gates")
        self.assertEqual(s["verdict"], "firing")
        got = of(alerts, "branch_red_rate")
        self.assertEqual(len(got), 1)
        self.assertEqual(got[0]["series"], "gates")
        msg = got[0]["message"]
        self.assertIn("50%", msg)
        self.assertIn("10%", msg)
        self.assertIn("10", msg)   # gate counts of the windows

    def test_quiet_when_stable(self):
        rows = self.prev_ok() + gates(9, 1, 2)
        st, alerts = da.evaluate(rows, None, NOW)
        self.assertEqual(sig(st, "branch_red_rate", "gates")["verdict"], "quiet")
        self.assertEqual(of(alerts, "branch_red_rate"), [])

    def test_quiet_when_absolute_rise_too_small(self):
        rows = gates(6, 4, 10) + gates(5, 5, 2)         # 40% -> 50%: +0.10 < 0.15
        st, alerts = da.evaluate(rows, None, NOW)
        self.assertEqual(sig(st, "branch_red_rate", "gates")["verdict"], "quiet")
        self.assertEqual(of(alerts, "branch_red_rate"), [])

    def test_quiet_when_ratio_too_small(self):
        rows = gates(5, 5, 10) + gates(3, 7, 2)         # 50% -> 70%: +0.20 but only 1.4x
        st, alerts = da.evaluate(rows, None, NOW)
        self.assertEqual(sig(st, "branch_red_rate", "gates")["verdict"], "quiet")
        self.assertEqual(of(alerts, "branch_red_rate"), [])

    def test_quiet_when_current_rate_below_floor(self):
        rows = gates(10, 0, 10) + gates(8, 2, 2)        # 0% -> 20%: below the 0.30 floor
        st, alerts = da.evaluate(rows, None, NOW)
        self.assertEqual(sig(st, "branch_red_rate", "gates")["verdict"], "quiet")
        self.assertEqual(of(alerts, "branch_red_rate"), [])

    def test_undecidable_with_few_gates_in_current_window(self):
        rows = self.prev_ok() + gates(0, 4, 2)          # 4 < 5 gates now
        st, alerts = da.evaluate(rows, None, NOW)
        self.assertEqual(sig(st, "branch_red_rate", "gates")["verdict"], "undecidable")
        self.assertEqual(of(alerts, "branch_red_rate"), [])

    def test_undecidable_with_few_gates_in_previous_window(self):
        rows = gates(3, 1, 10) + gates(5, 5, 2)
        st, alerts = da.evaluate(rows, None, NOW)
        self.assertEqual(sig(st, "branch_red_rate", "gates")["verdict"], "undecidable")
        self.assertEqual(of(alerts, "branch_red_rate"), [])

    def test_undecidable_without_any_gate(self):
        st, alerts = da.evaluate([], None, NOW)
        self.assertEqual(sig(st, "branch_red_rate", "gates")["verdict"], "undecidable")
        self.assertEqual(alerts, [])

    def test_exit_75_is_not_red(self):
        rows = self.prev_ok() + [grow(2, 75, i=i) for i in range(10)]
        st, alerts = da.evaluate(rows, None, NOW)
        self.assertEqual(sig(st, "branch_red_rate", "gates")["verdict"], "quiet")
        self.assertEqual(of(alerts, "branch_red_rate"), [])

    def test_master_checkout_gates_are_ignored(self):
        rows = self.prev_ok() + gates(9, 1, 2) + gates(0, 12, 1, worktree=MASTER)
        st, alerts = da.evaluate(rows, None, NOW)
        self.assertEqual(sig(st, "branch_red_rate", "gates")["verdict"], "quiet")
        self.assertEqual(of(alerts, "branch_red_rate"), [])

    def test_only_master_gates_is_undecidable(self):
        rows = gates(5, 5, 10, worktree=MASTER) + gates(0, 10, 2, worktree=MASTER)
        st, alerts = da.evaluate(rows, None, NOW)
        self.assertEqual(sig(st, "branch_red_rate", "gates")["verdict"], "undecidable")
        self.assertEqual(of(alerts, "branch_red_rate"), [])

    def test_nucleos_trees_worktree_counts_as_off_master(self):
        tw = "C:\\Users\\x\\.nucleos-trees\\t1\\n2"
        rows = gates(9, 1, 10, worktree=tw) + gates(5, 5, 2, worktree=tw)
        st, alerts = da.evaluate(rows, None, NOW)
        self.assertEqual(len(of(alerts, "branch_red_rate")), 1)

    def test_state_in_is_not_mutated(self):
        first, _ = da.evaluate(self.prev_ok() + gates(5, 5, 2), None, NOW)
        snapshot = copy.deepcopy(first)
        da.evaluate(gates(0, 3, 0.5), first, NOW + 60)
        self.assertEqual(first, snapshot)

    def test_silent_for_24h_after_an_alert(self):
        rows = self.prev_ok() + gates(5, 5, 2)
        st, alerts = da.evaluate(rows, None, NOW)
        self.assertEqual(len(of(alerts, "branch_red_rate")), 1)
        st2, again = da.evaluate([], st, NOW + 3600)
        self.assertEqual(sig(st2, "branch_red_rate", "gates")["verdict"], "firing")
        self.assertEqual(of(again, "branch_red_rate"), [])


# ----------------------------------------------------------------------------- D8

def leaf_rows(n: int, n75: int, age_days: float = 1.0) -> list[dict]:
    rows = []
    for i in range(n):
        code = 75 if i < n75 else 0
        rows.append(grow(age_days, code, agent=f"leaf-{i}", gate=False, i=i))
    return rows


class TreeHealthTests(unittest.TestCase):
    QUIET = tree(20, 2, 20, 2)

    def test_firing_on_failed_share_rise(self):
        st, alerts = da.evaluate([], None, NOW, extras=tree(20, 6, 20, 2))   # 30% vs 10%
        self.assertEqual(sig(st, "tree_health", "nodes")["verdict"], "firing")
        got = of(alerts, "tree_health")
        self.assertEqual(len(got), 1)
        self.assertEqual(got[0]["series"], "nodes")

    def test_quiet_when_share_stable(self):
        st, alerts = da.evaluate([], None, NOW, extras=self.QUIET)
        self.assertEqual(sig(st, "tree_health", "nodes")["verdict"], "quiet")
        self.assertEqual(of(alerts, "tree_health"), [])

    def test_quiet_when_absolute_rise_too_small(self):
        st, alerts = da.evaluate([], None, NOW, extras=tree(100, 7, 100, 2))   # +0.05
        self.assertEqual(sig(st, "tree_health", "nodes")["verdict"], "quiet")
        self.assertEqual(of(alerts, "tree_health"), [])

    def test_quiet_when_ratio_too_small(self):
        st, alerts = da.evaluate([], None, NOW, extras=tree(20, 11, 20, 10))   # 55% vs 50%
        self.assertEqual(sig(st, "tree_health", "nodes")["verdict"], "quiet")
        self.assertEqual(of(alerts, "tree_health"), [])

    def test_undecidable_when_db_unavailable(self):
        for extras in (None, {}, {"tree_nodes": None}):
            st, alerts = da.evaluate([], None, NOW, extras=extras)
            s = sig(st, "tree_health", "nodes")
            self.assertEqual(s["verdict"], "undecidable", extras)
            self.assertIn("db unavailable", s["reason"])
            self.assertEqual(of(alerts, "tree_health"), [])

    def test_undecidable_with_few_closed_nodes(self):
        for extras in (tree(9, 9, 20, 2), tree(20, 10, 9, 0)):
            st, alerts = da.evaluate([], None, NOW, extras=extras)
            self.assertEqual(sig(st, "tree_health", "nodes")["verdict"], "undecidable")
            self.assertEqual(of(alerts, "tree_health"), [])

    def test_leaves_without_self_check_fire(self):
        rows = leaf_rows(12, 3)                                    # 25% exit 75
        st, alerts = da.evaluate(rows, None, NOW, extras=self.QUIET)
        self.assertEqual(sig(st, "tree_health", "nodes")["verdict"], "firing")
        got = of(alerts, "tree_health")
        self.assertEqual(len(got), 1)
        self.assertIn("self-check", got[0]["message"])

    def test_leaves_with_share_at_ten_percent_are_quiet(self):
        st, alerts = da.evaluate(leaf_rows(10, 1), None, NOW, extras=self.QUIET)   # 10% is not > 10%
        self.assertEqual(sig(st, "tree_health", "nodes")["verdict"], "quiet")
        self.assertEqual(of(alerts, "tree_health"), [])

    def test_too_few_leaf_runs_do_not_fire(self):
        st, alerts = da.evaluate(leaf_rows(9, 6), None, NOW, extras=self.QUIET)
        self.assertEqual(sig(st, "tree_health", "nodes")["verdict"], "quiet")
        self.assertEqual(of(alerts, "tree_health"), [])

    def test_old_leaf_runs_do_not_count(self):
        st, alerts = da.evaluate(leaf_rows(12, 12, age_days=9), None, NOW, extras=self.QUIET)
        self.assertEqual(sig(st, "tree_health", "nodes")["verdict"], "quiet")
        self.assertEqual(of(alerts, "tree_health"), [])

    def test_non_leaf_agents_do_not_count(self):
        rows = [grow(1, 75, agent=f"agent-{i}", gate=False, i=i) for i in range(12)]
        st, alerts = da.evaluate(rows, None, NOW, extras=self.QUIET)
        self.assertEqual(sig(st, "tree_health", "nodes")["verdict"], "quiet")
        self.assertEqual(of(alerts, "tree_health"), [])

    def test_state_in_is_not_mutated(self):
        first, _ = da.evaluate(leaf_rows(12, 3), None, NOW, extras=self.QUIET)
        snapshot = copy.deepcopy(first)
        da.evaluate([], first, NOW + 60, extras=tree(20, 8, 20, 2))
        self.assertEqual(first, snapshot)

    def test_silent_for_24h_after_an_alert(self):
        st, alerts = da.evaluate([], None, NOW, extras=tree(20, 6, 20, 2))
        self.assertEqual(len(of(alerts, "tree_health")), 1)
        st2, again = da.evaluate([], st, NOW + 3600, extras=tree(20, 6, 20, 2))
        self.assertEqual(sig(st2, "tree_health", "nodes")["verdict"], "firing")
        self.assertEqual(of(again, "tree_health"), [])


# ----------------------------------------------------------------------------- D9

class DiskTests(unittest.TestCase):
    def test_firing_below_30_gb(self):
        st, alerts = da.evaluate([], None, NOW, extras={"disk": {"free": 20 * GB}})
        self.assertEqual(sig(st, "disk", "volume")["verdict"], "firing")
        got = of(alerts, "disk")
        self.assertEqual(len(got), 1)
        self.assertEqual(got[0]["series"], "volume")

    def test_quiet_at_exactly_30_gb(self):
        st, alerts = da.evaluate([], None, NOW, extras={"disk": {"free": 30 * GB}})
        self.assertEqual(sig(st, "disk", "volume")["verdict"], "quiet")
        self.assertEqual(of(alerts, "disk"), [])

    def test_firing_on_loss_over_10_gb_in_24h(self):
        st = da.new_state()
        st["disk_samples"] = [[NOW - 20 * 3600, 100 * GB], [NOW - 3600, 95 * GB]]
        new, alerts = da.evaluate([], st, NOW, extras={"disk": {"free": 85 * GB}})   # lost 15 GB
        self.assertEqual(sig(new, "disk", "volume")["verdict"], "firing")
        self.assertEqual(len(of(alerts, "disk")), 1)

    def test_quiet_on_loss_of_exactly_10_gb(self):
        st = da.new_state()
        st["disk_samples"] = [[NOW - 20 * 3600, 100 * GB]]
        new, alerts = da.evaluate([], st, NOW, extras={"disk": {"free": 90 * GB}})
        self.assertEqual(sig(new, "disk", "volume")["verdict"], "quiet")
        self.assertEqual(of(alerts, "disk"), [])

    def test_quiet_when_free_grew(self):
        st = da.new_state()
        st["disk_samples"] = [[NOW - 20 * 3600, 60 * GB]]
        new, alerts = da.evaluate([], st, NOW, extras={"disk": {"free": 100 * GB}})
        self.assertEqual(sig(new, "disk", "volume")["verdict"], "quiet")
        self.assertEqual(of(alerts, "disk"), [])

    def test_samples_older_than_24h_do_not_count_and_are_pruned(self):
        st = da.new_state()
        st["disk_samples"] = [[NOW - 30 * 3600, 300 * GB], [NOW - 2 * 3600, 90 * GB]]
        new, alerts = da.evaluate([], st, NOW, extras={"disk": {"free": 85 * GB}})   # 5 GB vs oldest in 24 h
        self.assertEqual(sig(new, "disk", "volume")["verdict"], "quiet")
        self.assertEqual(of(alerts, "disk"), [])
        stamps = [s[0] for s in new["disk_samples"]]
        self.assertNotIn(NOW - 30 * 3600, stamps)
        self.assertIn(NOW - 2 * 3600, stamps)

    def test_current_sample_is_appended(self):
        new, _ = da.evaluate([], None, NOW, extras={"disk": {"free": 80 * GB}})
        self.assertEqual(new["disk_samples"][-1], [NOW, 80 * GB])

    def test_undecidable_without_disk_reading(self):
        for extras in (None, {}, {"disk": None}):
            st, alerts = da.evaluate([], None, NOW, extras=extras)
            self.assertEqual(sig(st, "disk", "volume")["verdict"], "undecidable", extras)
            self.assertEqual(of(alerts, "disk"), [])

    def test_state_in_is_not_mutated(self):
        st = da.new_state()
        st["disk_samples"] = [[NOW - 3600, 100 * GB]]
        snapshot = copy.deepcopy(st)
        da.evaluate([], st, NOW, extras={"disk": {"free": 10 * GB}})
        self.assertEqual(st, snapshot)

    def test_silent_for_24h_after_an_alert(self):
        st, alerts = da.evaluate([], None, NOW, extras={"disk": {"free": 20 * GB}})
        self.assertEqual(len(of(alerts, "disk")), 1)
        st2, again = da.evaluate([], st, NOW + 3600, extras={"disk": {"free": 19 * GB}})
        self.assertEqual(sig(st2, "disk", "volume")["verdict"], "firing")
        self.assertEqual(of(again, "disk"), [])


# ----------------------------------------------------------------------------- helpers

class ReadTreeNodesTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.dir = Path(self._tmp.name)

    def test_counts_both_windows(self):
        path = str(self.dir / "nucleos.db")
        conn = sqlite3.connect(path)
        conn.execute("CREATE TABLE work_nodes (id TEXT PRIMARY KEY, status TEXT, closed_at TEXT)")
        rows = [
            ("a", "done", NOW - 1 * DAY), ("b", "failed", NOW - 3 * DAY),
            ("c", "done", NOW - 6.5 * DAY), ("d", "done", NOW - 6.9 * DAY),          # cur: 4, failed 1
            ("e", "failed", NOW - 8 * DAY), ("f", "failed", NOW - 10 * DAY),
            ("g", "done", NOW - 13 * DAY),                                           # prev: 3, failed 2
            ("h", "failed", NOW - 15 * DAY),                                         # too old
            ("i", "done", NOW + 3600),                                               # in the future
        ]
        for rid, status, t in rows:
            conn.execute("INSERT INTO work_nodes VALUES (?,?,?)", (rid, status, iso_utc(t)))
        conn.execute("INSERT INTO work_nodes VALUES ('j', 'running', NULL)")          # never closed
        conn.commit()
        conn.close()
        self.assertEqual(da.read_tree_nodes(path, NOW),
                         {"cur": {"closed": 4, "failed": 1}, "prev": {"closed": 3, "failed": 2}})

    def test_missing_file_is_none(self):
        self.assertIsNone(da.read_tree_nodes(str(self.dir / "nope.db"), NOW))

    def test_bad_schema_is_none(self):
        path = str(self.dir / "other.db")
        conn = sqlite3.connect(path)
        conn.execute("CREATE TABLE unrelated (x INTEGER)")
        conn.commit()
        conn.close()
        self.assertIsNone(da.read_tree_nodes(path, NOW))

    def test_not_a_database_is_none(self):
        path = self.dir / "junk.db"
        path.write_bytes(b"this is not sqlite" * 100)
        self.assertIsNone(da.read_tree_nodes(str(path), NOW))

    def test_locked_database_is_none_and_quick(self):
        path = str(self.dir / "locked.db")
        make_db(path, (12, 1), (12, 1))
        holder = sqlite3.connect(path, isolation_level=None)
        self.addCleanup(holder.close)
        holder.execute("BEGIN EXCLUSIVE")
        started = time.monotonic()
        self.assertIsNone(da.read_tree_nodes(path, NOW))
        self.assertLess(time.monotonic() - started, 5.0)

    def test_does_not_write(self):
        path = str(self.dir / "ro.db")
        make_db(path, (12, 1), (12, 1))
        before = Path(path).read_bytes()
        da.read_tree_nodes(path, NOW)
        self.assertEqual(Path(path).read_bytes(), before)


class DiskHelperTests(unittest.TestCase):
    def test_dev_home_honours_env(self):
        with tempfile.TemporaryDirectory() as tmp, mock.patch.dict(os.environ, {"NUCLEOS_DEV_HOME": tmp}):
            self.assertEqual(Path(da.dev_home()), Path(tmp))

    def test_dev_home_default(self):
        env = {k: v for k, v in os.environ.items() if k != "NUCLEOS_DEV_HOME"}
        with mock.patch.dict(os.environ, env, clear=True):
            self.assertEqual(str(da.dev_home()).replace("/", "\\").lower(), "c:\\nucleos-dev")

    def test_read_disk_reports_free_bytes(self):
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(da.shutil, "disk_usage", return_value=Usage(500 * GB, 400 * GB, 100 * GB)) as du:
            self.assertEqual(da.read_disk(Path(tmp)), {"free": 100 * GB})
            self.assertEqual(du.call_count, 1)

    def test_read_disk_default_path_is_dev_home(self):
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.dict(os.environ, {"NUCLEOS_DEV_HOME": tmp}), \
                mock.patch.object(da.shutil, "disk_usage", return_value=Usage(500 * GB, 400 * GB, 70 * GB)):
            self.assertEqual(da.read_disk(), {"free": 70 * GB})

    def test_read_disk_nonexistent_path_is_none(self):
        with tempfile.TemporaryDirectory() as tmp:
            self.assertIsNone(da.read_disk(Path(tmp) / "does-not-exist"))

    def test_read_disk_failure_is_none(self):
        with tempfile.TemporaryDirectory() as tmp, \
                mock.patch.object(da.shutil, "disk_usage", side_effect=OSError("boom")):
            self.assertIsNone(da.read_disk(Path(tmp)))


# ----------------------------------------------------------------------------- wiring

class WiringTests(unittest.TestCase):
    def setUp(self):
        self._tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmp.cleanup)
        self.base = Path(self._tmp.name) / "heavy"
        self.base.mkdir()
        self.home = Path(self._tmp.name) / "devhome"
        self.home.mkdir()

    def env(self, db: str):
        return mock.patch.dict(os.environ, {"NUCLEOS_DB": db, "NUCLEOS_DEV_HOME": str(self.home)})

    def test_tick_with_missing_db_still_returns_empty_and_writes_current(self):
        with self.env(str(self.base / "missing.db")), \
                mock.patch.object(da.shutil, "disk_usage", return_value=Usage(500 * GB, 100 * GB, 400 * GB)):
            alerts = da.tick(self.base, NOW)
        self.assertEqual(alerts, [])
        self.assertTrue((da.anomalies_dir(self.base) / "current.json").is_file())

    def test_tick_feeds_tree_nodes_from_nucleos_db(self):
        db = str(self.base / "nucleos.db")
        make_db(db, (20, 6), (20, 2))
        with self.env(db), \
                mock.patch.object(da.shutil, "disk_usage", return_value=Usage(500 * GB, 100 * GB, 400 * GB)):
            alerts = da.tick(self.base, NOW)
        self.assertEqual(len(of(alerts, "tree_health")), 1)

    def test_tick_feeds_disk_reading(self):
        with self.env(str(self.base / "missing.db")), \
                mock.patch.object(da.shutil, "disk_usage", return_value=Usage(500 * GB, 490 * GB, 10 * GB)):
            alerts = da.tick(self.base, NOW)
        self.assertEqual(len(of(alerts, "disk")), 1)

    def test_replay_feeds_extras_and_keeps_state_unwritten(self):
        db = str(self.base / "nucleos.db")
        make_db(db, (20, 6), (20, 2))
        with self.env(db), \
                mock.patch.object(da.shutil, "disk_usage", return_value=Usage(500 * GB, 490 * GB, 10 * GB)):
            alerts = da.replay(self.base, 86400.0, NOW)
        self.assertEqual(len(of(alerts, "tree_health")), 1)
        self.assertEqual(len(of(alerts, "disk")), 1)
        self.assertFalse(da.anomalies_dir(self.base).exists())


if __name__ == "__main__":
    unittest.main()
