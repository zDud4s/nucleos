"""dev_anomalies: pure engine fixtures, incremental reading, state and CLI."""
from __future__ import annotations

import io
import json
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stdout
from pathlib import Path

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
import dev_anomalies as da  # noqa: E402

T0 = 1_760_000_000.0  # fixed clock; the engine only sees row timestamps


def iso(t: float) -> str:
    return time.strftime("%Y-%m-%dT%H:%M:%S+0000", time.gmtime(t))


def row(i: int, cpu=100.0, **kw) -> dict:
    r = {"ts": iso(T0 + i * 600), "kind": "cargo", "argv": ["cargo", "build", "-p", "core"],
         "run_s": cpu + 5, "cpu_s": cpu, "exit": 0, "compiled": True, "src_state": f"src{i:04d}" + "0" * 30,
         "sccache_hits": 90, "sccache_misses": 10, "full": False}
    r.update(kw)
    return r


def steady(n=15, cpu=100.0):
    return [row(i, cpu + (i % 3)) for i in range(n)]


def end(rows):
    return parse(rows[-1]["ts"]) + 10


def parse(s):
    return da.parse_ts(s)


class SeriesKeyTests(unittest.TestCase):
    def test_drops_filters_and_paths(self):
        a = da.series_key({"kind": "cargo", "argv": ["cargo", "test", "-p", "core", "--lib", "--", "name1"]})
        b = da.series_key({"kind": "cargo", "argv": ["cargo", "test", "-p", "core", "--lib", "--", "name2"]})
        self.assertEqual(a, b)
        self.assertIn("p:core", a)
        self.assertIn("--lib", a)

    def test_full_and_crate_split_series(self):
        base = {"kind": "cargo", "argv": ["cargo", "test", "-p", "core"]}
        self.assertNotEqual(da.series_key(base), da.series_key({**base, "full": True}))
        self.assertNotEqual(da.series_key(base),
                            da.series_key({**base, "argv": ["cargo", "test", "-p", "other"]}))

    def test_exclusions(self):
        self.assertTrue(da.is_valid(row(0)))
        for bad in ({"exit": 75}, {"exit": 76}, {"preempted": True}, {"fp_hit": True},
                    {"cache": "hit"}, {"broker_error": "x"}, {"run_s": 0}):
            self.assertFalse(da.is_valid(row(0, **bad)), bad)


class EngineTests(unittest.TestCase):
    def test_judge_three_states(self):
        base = [100.0 + i % 3 for i in range(20)]
        self.assertIs(da.judge(None, base)[0], da.Verdict.Undecidable)
        self.assertIs(da.judge(100.0, base[:5])[0], da.Verdict.Undecidable)
        self.assertIs(da.judge(105.0, base)[0], da.Verdict.Quiet)
        self.assertIs(da.judge(400.0, base)[0], da.Verdict.Firing)

    def test_triple_condition(self):
        # tiny median: 5 dispersions and 1.5x pass at 40 s, but +30 s needs > 31
        base = [1.0] * 20
        self.assertIs(da.judge(20.0, base)[0], da.Verdict.Quiet)   # below median + 30
        self.assertIs(da.judge(40.0, base)[0], da.Verdict.Firing)
        # big median: +30 s and 1.5x pass, but 5 dispersions (10% floor) is the binding one
        big = [1000.0] * 20
        self.assertIs(da.judge(1400.0, big)[0], da.Verdict.Quiet)
        self.assertIs(da.judge(1600.0, big)[0], da.Verdict.Firing)

    def test_dead_band(self):
        base = [100.0] * 20          # entry = max(100+5*10, 150, 130) = 150
        self.assertIs(da.judge(140.0, base, True)[0], da.Verdict.Firing)   # > 150 * 0.85
        self.assertIs(da.judge(140.0, base, False)[0], da.Verdict.Quiet)
        self.assertIs(da.judge(120.0, base, True)[0], da.Verdict.Quiet)

    def test_step_does_not_reset_on_undecidable(self):
        st = da.new_state()
        da._step(st, "x", "s", da.Verdict.Firing, "", T0)
        da._step(st, "x", "s", da.Verdict.Undecidable, "no", T0 + 1)
        sig, speaks = da._step(st, "x", "s", da.Verdict.Firing, "", T0 + 2)
        self.assertEqual(sig["streak"], 2)
        self.assertFalse(speaks)
        sig, speaks = da._step(st, "x", "s", da.Verdict.Firing, "", T0 + 3)
        self.assertTrue(speaks)
        da._step(st, "x", "s", da.Verdict.Quiet, "", T0 + 4)
        self.assertEqual(st["signals"]["x|s"]["streak"], 0)


class DetectorTests(unittest.TestCase):
    def test_build_drift_fires_once_after_three_runs_and_stays_silent(self):
        rows = steady() + [row(15 + i, 400.0) for i in range(6)]
        st, alerts = da.evaluate(rows, None, end(rows))
        drift = [a for a in alerts if a["signal"] == "build_drift"]
        self.assertEqual(len(drift), 1)
        self.assertIn("sccache hit rate 90%", drift[0]["message"])
        self.assertIn("src0015", drift[0]["message"])  # first src_state of the streak

    def test_steady_log_is_quiet(self):
        rows = steady(40)
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual(alerts, [])

    def test_two_slow_runs_do_not_speak_and_quiet_resets(self):
        rows = steady() + [row(15, 400.0), row(16, 400.0), row(17, 101.0), row(18, 400.0)]
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual(alerts, [])

    def test_undecidable_run_keeps_streak(self):
        rows = steady() + [row(15, 400.0), row(16, 400.0), row(17, 100.0, cpu_s=None, build_s=None,
                                                               run_s=410.0), row(18, 400.0)]
        # the metric-less run has neither cpu_s nor build_s: it never reaches the drift judge
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual(len([a for a in alerts if a["signal"] == "build_drift"]), 1)

    def test_too_few_samples_is_undecidable(self):
        rows = steady(5) + [row(5 + i, 900.0) for i in range(4)]
        st, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual(alerts, [])
        self.assertEqual(st["signals"][f"build_drift|{da.series_key(rows[0])}|compiled"]["verdict"], "undecidable")

    def test_silence_window_and_ack(self):
        rows = steady() + [row(15 + i, 400.0) for i in range(3)]
        st, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual(len(alerts), 1)
        later = [row(18 + i, 400.0) for i in range(3)]  # same day: silenced
        st, alerts = da.evaluate(later, st, end(later))
        self.assertEqual(alerts, [])
        # 25 h later the signal may speak again
        far = [dict(r, ts=iso(T0 + 3 * 86400 + i * 600)) for i, r in enumerate(later)]
        _, alerts = da.evaluate(far, st, end(far))
        self.assertEqual(len([a for a in alerts if a["signal"] == "build_drift"]), 1)
        # an ack silences it instead
        st["acks"]["build_drift"] = T0 + 10 * 86400
        _, alerts = da.evaluate(far, st, end(far))
        self.assertEqual(alerts, [])

    def test_test_slow(self):
        rows = [row(i, 50.0, test_s=60.0 + i % 3, tests_total=10) for i in range(15)]
        rows += [row(15 + i, 50.0, test_s=300.0, tests_total=10) for i in range(3)]
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual([a["signal"] for a in alerts], ["test_slow"])

    def test_test_slow_ignores_near_zero_baseline(self):
        rows = [row(i, 50.0, test_s=1.0, tests_total=10) for i in range(15)]
        rows += [row(15 + i, 50.0, test_s=300.0, tests_total=10) for i in range(3)]
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual(alerts, [])

    def test_sccache_cold(self):
        rows = steady()
        rows += [row(15 + i, 100.0 + i % 3, sccache_hits=10, sccache_misses=90) for i in range(3)]
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual([a["signal"] for a in alerts], ["sccache_cold"])

    def test_sccache_cold_needs_a_warm_baseline(self):
        rows = [row(i, 100.0 + i % 3, sccache_hits=60, sccache_misses=40) for i in range(15)]
        rows += [row(15 + i, 100.0, sccache_hits=10, sccache_misses=90) for i in range(3)]
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual(alerts, [])

    def test_flaky_name_twice_in_a_week(self):
        rows = [row(0, tests_flaky_names=["a::t"]), row(1), row(2, tests_flaky_names=["a::t"])]
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual([a["signal"] for a in alerts], ["flaky"])
        one = [row(0, tests_flaky_names=["a::t"])]
        _, alerts = da.evaluate(one, None, end(one))
        self.assertEqual(alerts, [])

    def test_red_then_green_on_one_commit_never_speaks(self):
        # src_state is the commit: red-then-green is the ordinary RED/GREEN retest loop
        rows = []
        for i in range(12):
            sha = f"{i:040d}"
            rows += [row(2 * i, exit=1, tests_total=5, src_state=sha),
                     row(2 * i + 1, exit=0, tests_total=5, src_state=sha)]
        st, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual(alerts, [])
        pair = next(v for k, v in st["signals"].items() if k.startswith("flaky|argv:"))
        self.assertEqual(pair["info"]["commits"], 12)   # still kept as evidence

    def test_stall_immediate_and_high_on_repeat(self):
        s1 = row(0, exit=76, run_s=0.0)
        _, alerts = da.evaluate([s1], None, end([s1]))
        self.assertEqual((alerts[0]["signal"], alerts[0]["priority"]), ("stall", "normal"))
        s2 = row(1, exit=76, run_s=0.0)
        st, _ = da.evaluate([s1], None, end([s1]))
        st["signals"][next(iter(st["signals"]))]["last_alert"] = 0.0  # let the repeat speak
        _, alerts = da.evaluate([s2], st, end([s2]))
        self.assertEqual(alerts[0]["priority"], "high")

    def test_contention_hourly(self):
        rows = []
        for h in range(24 * 3):
            for k in range(4):
                rows.append(row(0, ts=iso(T0 + h * 3600 + k * 600), wait_token_s=1.0, wait_lock_s=0.0,
                                argv=["cargo", "check"]))
        for h in range(24 * 3, 24 * 3 + 4):
            for k in range(4):
                rows.append(row(0, ts=iso(T0 + h * 3600 + k * 600), wait_token_s=200.0, wait_lock_s=50.0,
                                argv=["cargo", "check"]))
        now = T0 + (24 * 3 + 6) * 3600
        _, alerts = da.evaluate(rows, None, now)
        self.assertEqual([a["signal"] for a in alerts], ["contention"])

    def test_replay_of_a_step_alerts_exactly_once(self):
        rows = steady(20) + [row(20 + i, 500.0) for i in range(30)]
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual(len(alerts), 1)

    def test_bad_row_is_swallowed(self):
        st, alerts = da.evaluate([{"ts": "garbage"}, {"ts": iso(T0), "argv": 5}, "x"] + steady(), None, T0 + 1e5)
        self.assertEqual(alerts, [])

    def test_evaluate_is_pure(self):
        st0 = da.new_state()
        rows = steady()
        da.evaluate(rows, st0, end(rows))
        self.assertEqual(st0, da.new_state())

class CalibrationTests(unittest.TestCase):
    """Behaviour changes of the 30 d replay calibration (docs/develop/autonomy-measurements.md)."""

    def test_script_runner_series_is_not_a_drift_series(self):
        gate = dict(argv=["bash", "scripts/gate_runner.sh"], kind="auto")
        rows = [row(i, 100.0 + i % 3, **gate) for i in range(15)] + [row(15 + i, 900.0, **gate) for i in range(5)]
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual(alerts, [])

    def test_compiled_and_warm_runs_have_separate_baselines(self):
        # 15 no-op runs of 5 s, then 3 compiling runs of 100 s: not a drift of the same population
        rows = [row(i, 5.0 + i % 2, compiled=False) for i in range(15)]
        rows += [row(15 + i, 100.0, compiled=True) for i in range(3)]
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual([a for a in alerts if a["signal"] == "build_drift"], [])

    def test_build_drift_ignores_runs_that_compiled_nothing(self):
        rows = [row(i, 5.0 + i % 2, compiled=False) for i in range(15)]
        rows += [row(15 + i, 900.0, compiled=False) for i in range(5)]
        st, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual(alerts, [])
        self.assertFalse([k for k in st["signals"] if k.startswith("build_drift|")])

    def test_entry_must_clear_the_series_own_p90(self):
        # bimodal series: 20 runs near 100 s and 5 near 600 s. 700 s x3 is above median + 5 dispersions
        # (150) but inside 1.25 x p90 (750): the series' normal tail, not a regression.
        rows = [row(i, 600.0 if i % 5 == 4 else 100.0 + i % 3) for i in range(25)]
        rows += [row(25 + i, 700.0) for i in range(3)]
        _, alerts = da.evaluate(rows, None, end(rows))
        self.assertEqual([a for a in alerts if a["signal"] == "build_drift"], [])
        self.assertGreater(da.thresholds([100.0] * 20 + [600.0] * 5)["entry"], 700.0)

    def test_filtered_runs_are_a_separate_series(self):
        a = da.series_key({"kind": "node", "argv": ["npx", "vitest", "run"]})
        b = da.series_key({"kind": "node", "argv": ["npx", "vitest", "run", "src/a.test.ts"]})
        c = da.series_key({"kind": "node", "argv": ["npx", "vitest", "run", "--root", "C:/wt/shell"]})
        self.assertNotEqual(a, b)
        self.assertEqual(a, c)           # a flag value is not a filter
        n1 = da.series_key({"kind": "cargo", "argv": ["cargo", "nextest", "run", "-p", "x"]})
        n2 = da.series_key({"kind": "cargo", "argv": ["cargo", "nextest", "run", "-p", "x", "t"]})
        self.assertNotEqual(n1, n2)
        cl = da.series_key({"kind": "cargo", "argv": ["cargo", "clippy", "-p", "x", "--", "-D", "warnings"]})
        self.assertNotIn("filtered", cl)

    def test_permanent_regression_stays_out_of_the_baseline_until_the_cap(self):
        rows = steady() + [row(15 + i, 400.0) for i in range(25)]
        st, alerts = da.evaluate(rows, None, end(rows))
        sig = st["signals"][f"build_drift|{da.series_key(rows[0])}|compiled"]
        self.assertTrue(sig["firing"])                       # without the hold it re-baselined by now
        self.assertEqual(len(alerts), 1)
        rows = steady() + [row(15 + i, 400.0) for i in range(da.HOLD_MAX + 40)]
        st, _ = da.evaluate(rows, None, end(rows))
        sig = st["signals"][f"build_drift|{da.series_key(rows[0])}|compiled"]
        self.assertFalse(sig["firing"])                      # past the cap the level is the new normal

    def test_a_single_outlier_still_enters_the_baseline(self):
        rows = steady() + [row(15, 400.0)] + steady(5)
        st, _ = da.evaluate(rows, None, end(rows))
        ser = st["series"][f"{da.series_key(rows[0])}|compiled"]
        self.assertIn(400.0, [v for _, v in ser["cpu_s"]])

    def test_contention_counts_the_token_queue_wait(self):
        # the exit-75 runs wait in the token queue (wait_token_s); slot and lock stay near zero
        rows = []
        for h in range(24 * 3):
            for k in range(4):
                rows.append(row(0, ts=iso(T0 + h * 3600 + k * 600), wait_token_s=1.0, argv=["cargo", "check"]))
        for h in range(24 * 3, 24 * 3 + 4):
            for k in range(4):
                rows.append(row(0, ts=iso(T0 + h * 3600 + k * 600), wait_token_s=540.0, wait_slot_s=0.0,
                                wait_lock_s=0.005, argv=["cargo", "check"]))
        _, alerts = da.evaluate(rows, None, T0 + (24 * 3 + 6) * 3600)
        self.assertEqual([a["signal"] for a in alerts], ["contention"])
        self.assertIn("p50 queue wait 540s", alerts[0]["message"])


class IoTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.base = Path(self.tmp.name)
        self.log = self.base / "log.jsonl"

    def tearDown(self):
        self.tmp.cleanup()

    def test_incomplete_last_line_is_not_consumed(self):
        a, b = json.dumps({"x": 1}), json.dumps({"x": 2})
        self.log.write_bytes((a + "\n" + b[:5]).encode())
        rows, cur = da.read_new_rows(self.log, 0)
        self.assertEqual(rows, [{"x": 1}])
        self.assertEqual(cur, len(a) + 1)
        with open(self.log, "ab") as f:
            f.write((b[5:] + "\n").encode())
        rows, cur2 = da.read_new_rows(self.log, cur)
        self.assertEqual(rows, [{"x": 2}])
        self.assertEqual(cur2, self.log.stat().st_size)
        self.assertEqual(da.read_new_rows(self.log, cur2), ([], cur2))

    def test_shrunk_log_restarts(self):
        self.log.write_text('{"x":1}\n')
        self.assertEqual(da.read_new_rows(self.log, 999)[0], [{"x": 1}])

    def test_tick_is_incremental_and_atomic(self):
        now = T0 + 20 * 600 + 3600
        rows = steady() + [row(15 + i, 400.0) for i in range(5)]
        self.log.write_text("".join(json.dumps(r) + "\n" for r in rows))
        alerts = da.tick(self.base, now)
        adir = da.anomalies_dir(self.base)
        self.assertEqual(len(alerts), 1)
        self.assertTrue((adir / "last_tick").exists())
        self.assertEqual(len((adir / "history.jsonl").read_text().splitlines()), 1)
        self.assertFalse(list(adir.glob("*.tmp*")))
        state = da.load_state(adir)
        self.assertEqual(state["cursor"], self.log.stat().st_size)
        self.assertEqual(da.tick(self.base, now + 10), [])  # nothing new, nothing repeated
        self.assertEqual(len((adir / "history.jsonl").read_text().splitlines()), 1)

    def test_tick_never_raises(self):
        (self.base / "anomalies").write_text("a file where the dir should be")
        self.assertEqual(da.tick(self.base, T0), [])
        self.assertEqual(da.main(["tick"], self.base), 0)

    def test_cli_report_explain_ack_replay(self):
        now = time.time()
        rows = []
        for i in range(15):
            rows.append(row(0, ts=iso(now - 40000 + i * 600), cpu_s=100.0 + i % 3))
        for i in range(4):
            rows.append(row(0, ts=iso(now - 30000 + i * 600), cpu_s=400.0))
        self.log.write_text("".join(json.dumps(r) + "\n" for r in rows))
        da.tick(self.base, now)
        key = da.series_key(rows[0])
        buf = io.StringIO()
        with redirect_stdout(buf):
            da.main(["report", "--since", "7d"], self.base)
            da.main(["explain", "build_drift", "core"], self.base)
            self.assertEqual(da.main(["ack", "build_drift"], self.base), 0)
            da.main(["replay", "--since", "30d"], self.base)
        out = buf.getvalue()
        self.assertIn("FIRING", out)
        self.assertIn("build_drift", out)
        self.assertIn(key, out)
        self.assertIn("thresholds", out)
        self.assertIn("1 alert(s)", out)
        state = da.load_state(da.anomalies_dir(self.base))
        self.assertGreater(state["acks"]["build_drift"], now)
        self.assertEqual(state["cursor"], self.log.stat().st_size)  # replay wrote nothing


if __name__ == "__main__":
    unittest.main()
