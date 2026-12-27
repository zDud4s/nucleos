#!/usr/bin/env python3
"""Cover `scripts/push_gates.py` with fakes: no cargo, no broker, no real gate runs.

Run:  python scripts/tests/test_push_gates.py
"""
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent.parent
sys.path.insert(0, str(REPO / "scripts"))
import push_gates as pg  # noqa: E402


class CiParse(unittest.TestCase):
    def test_real_ci_yml_lists_gate_jobs(self):
        targets = {j["job"]: j["target"] for j in pg.ci_gate_jobs(REPO)}
        self.assertEqual(targets.get("core"), "core")
        self.assertEqual(targets.get("hooks"), "hooks")
        self.assertNotIn("plan", targets)

    def test_comments_and_plan(self):
        text = "name: x\njobs:\n  plan:\n    steps:\n      - run: echo\n  a:\n    needs: plan\n" \
               "    steps:\n      # bash scripts/gates.sh nope\n      - run: bash scripts/gates.sh alpha\n"
        jobs = pg.parse_ci_jobs(text)
        self.assertEqual([(j["job"], j["target"]) for j in jobs], [("plan", None), ("a", "alpha")])
        self.assertEqual(jobs[1]["needs"], ["plan"])


class GateDiff(unittest.TestCase):
    def test_parse(self):
        out = ("gate-diff: core <- core/src/a.rs\ngate-diff: core crates: nucleos-app nucleos-daemon\n"
               "gate-diff: hooks <- core/src/a.rs\ngate-diff: would run: core hooks\n")
        r = pg.parse_gate_diff(out)
        self.assertEqual(r["targets"], ["core", "hooks"])
        self.assertEqual(r["crates"], "nucleos-app nucleos-daemon")

    def test_all_four_leaves_crates_unset(self):
        r = pg.parse_gate_diff("gate-diff: core <- Cargo.toml\ngate-diff: core crates: all four (x)\n")
        self.assertIsNone(r["crates"])

    def test_plan_maps_targets_to_ci_jobs(self):
        class R:
            returncode = 0
            stdout = "gate-diff: hooks <- scripts/x.py\ngate-diff: would run: hooks\n"
            stderr = ""
        p = pg.plan("abc", REPO, "origin/master", runner=lambda *a, **k: R())
        self.assertEqual([j["job"] for j in p["jobs"]], ["hooks"])


class Flake(unittest.TestCase):
    def test_extract_functions_from_real_gates(self):
        src = pg.extract_functions((REPO / "scripts/gates.sh").read_text(encoding="utf-8"))
        for n in pg.FLAKE_FUNCS:
            self.assertIn(f"{n}() {{", src)

    def test_classifier_runs_gates_function(self):
        try:
            pg.bash_exe()
        except RuntimeError:
            self.skipTest("no bash")
        with tempfile.TemporaryDirectory() as d:
            log = Path(d) / "l.log"
            log.write_text("error[E0308]: mismatched types\n")
            self.assertIsNone(pg.classify_flake(log, REPO))


def fake_runner_factory(codes, classify):
    calls = []

    def job_runner(target, wt, crates, log_path):
        calls.append(target)
        log_path.write_text(f"output of {target} try {len(calls)}\n" * 3)
        return codes.pop(0)
    return calls, job_runner, (lambda log, wt: classify)


class RunJob(unittest.TestCase):
    def run_one(self, codes, flake):
        with tempfile.TemporaryDirectory() as d:
            calls, jr, cl = fake_runner_factory(list(codes), flake)
            res = pg.run_job({"job": "core", "target": "core"}, REPO, None, Path(d),
                             job_runner=jr, classifier=cl)
            return calls, res

    def test_green(self):
        calls, res = self.run_one([0], None)
        self.assertEqual((res["verdict"], len(calls)), ("pass", 1))

    def test_real_red_not_retried(self):
        calls, res = self.run_one([1], None)
        self.assertEqual((res["verdict"], len(calls)), ("fail", 1))
        self.assertIn("output of core", res["log_tail"])

    def test_flake_retried_once(self):
        calls, res = self.run_one([1, 0], "vitest_only_start_timeouts")
        self.assertEqual((res["verdict"], len(calls), res["retried_flake"]),
                         ("pass", 2, "vitest_only_start_timeouts"))

    def test_flake_twice_stays_red(self):
        calls, res = self.run_one([1, 1], "nextest_only_spawn_enoent")
        self.assertEqual((res["verdict"], len(calls)), ("fail", 2))

    def test_queue_timeout_is_not_a_red(self):
        calls, res = self.run_one([75], "x")
        self.assertEqual((res["verdict"], len(calls)), ("not_run", 1))


class Verify(unittest.TestCase):
    def planner(self, sha, wt, base):
        return {"sha": sha, "base": base, "crates": None,
                "jobs": [{"job": "core", "target": "core"}, {"job": "hooks", "target": "hooks"}]}

    def test_store_cache_and_fail_fast(self):
        with tempfile.TemporaryDirectory() as d:
            state = Path(d)
            ran = []

            def runner(job, wt, crates, log_dir, **kw):
                ran.append(job["job"])
                bad = job["job"] == "hooks"
                return {"job": job["job"], "target": job["target"], "verdict": "fail" if bad else "pass",
                        "exit": 1 if bad else 0, "attempts": [1], "retried_flake": None,
                        "seconds": 0.1, "log": "", "log_tail": "boom" if bad else ""}
            out = pg.verify("s1", REPO, state, "origin/master", planner=self.planner, runner=runner)
            self.assertEqual((out["verdict"], out["failing_job"], out["log_tail"]), ("red", "hooks", "boom"))
            stored = json.loads((state / "verdicts.json").read_text())
            self.assertEqual(stored["s1"]["core"]["verdict"], "pass")
            self.assertEqual(stored["s1"]["hooks"]["verdict"], "fail")
            ran.clear()  # core is green for this sha, so only hooks runs again
            pg.verify("s1", REPO, state, "origin/master", planner=self.planner, runner=runner)
            self.assertEqual(ran, ["hooks"])
            ran.clear()
            pg.verify("s1", REPO, state, "origin/master", force=True, planner=self.planner, runner=runner)
            self.assertEqual(ran, ["core", "hooks"])


class Tier(unittest.TestCase):
    def test_integration_checkouts_run_all(self):
        self.assertEqual(pg.job_tier(Path("/x/.nucleos/worktrees/postgate-1")), "all")
        self.assertEqual(pg.job_tier(Path("/x/.nucleos-trees/p/integration-1")), "all")
        self.assertEqual(pg.job_tier(Path("/x/.nucleos/worktrees/push-1")), "fast")

    def test_a_fast_green_never_answers_a_full_run(self):
        self.assertTrue(pg.reusable({"verdict": "pass", "tier": "fast"}, "fast"))
        self.assertFalse(pg.reusable({"verdict": "pass", "tier": "fast"}, "all"))
        self.assertTrue(pg.reusable({"verdict": "pass", "tier": "all"}, "fast"))
        self.assertTrue(pg.reusable({"verdict": "pass"}, "all"))
        self.assertFalse(pg.reusable({"verdict": "fail", "tier": "all"}, "fast"))

    def test_run_job_records_the_tier(self):
        with tempfile.TemporaryDirectory() as d:
            _, jr, cl = fake_runner_factory([0], None)
            res = pg.run_job({"job": "core", "target": "core"}, REPO / "x", None, Path(d),
                             job_runner=jr, classifier=cl)
            self.assertEqual(res["tier"], pg.job_tier(REPO / "x"))


class Cli(unittest.TestCase):
    def test_mismatched_sha_is_json_error(self):
        r = subprocess.run([sys.executable, str(REPO / "scripts/push_gates.py"), "plan", "--sha",
                            "0000000000000000", "--worktree", str(REPO)],
                           capture_output=True, text=True)
        self.assertEqual(r.returncode, 2)
        self.assertEqual(json.loads(r.stdout)["verdict"], "error")


if __name__ == "__main__":
    unittest.main()
