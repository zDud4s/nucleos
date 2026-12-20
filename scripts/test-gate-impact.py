#!/usr/bin/env python3
"""Cover `scripts/gate-impact.py`: yaml subset, globs, L0/L1 verdicts, the D5 log.

Pure in-memory inputs and a temp dir; no git history is read and nothing is built.

Run:  python scripts/test-gate-impact.py
"""
import importlib.util
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("gate_impact", HERE / "gate-impact.py")
gi = importlib.util.module_from_spec(spec)
sys.modules["gate_impact"] = gi
spec.loader.exec_module(gi)

YAML = """
version: 1
tests:
  groups:
    core:
      paths: [core/, Cargo.toml]
      reads:
        - core/MODULE_MAP.md   # a comment
        - "scripts/check_invariants.py"
      command: cargo nextest run
    shell:
      paths: [shell/]
      reads: []
    hooks:
      paths: [scripts/test-*.py, .claude/hooks/]
    extra:
      paths: [extra/]
      scanners:
        - name: lists
          test: python extra/t.py
          inputs: [extra/lists/**]
  full_sweep: [scripts/gates.sh]
  no_test:
    - docs/
"""


def ch(status, path):
    return gi.Change(status, path)


def load():
    return gi.load_map(YAML)


def run(b, m, **kw):
    groups, no_test, full = load()
    return gi.classify(b, m, groups, no_test, full, **kw)


class Yaml(unittest.TestCase):
    def test_groups_and_lists(self):
        groups, no_test, full = load()
        self.assertEqual(set(groups), {"core", "shell", "hooks", "extra"})
        self.assertEqual(groups["core"]["reads"], ["core/MODULE_MAP.md", "scripts/check_invariants.py"])
        self.assertEqual(groups["shell"]["reads"], [])
        self.assertEqual(no_test, ["docs/"])
        self.assertEqual(full, ["scripts/gates.sh"])
        self.assertIsNone(groups["core"]["scanners"])
        self.assertEqual(groups["extra"]["scanners"][0]["inputs"], ["extra/lists/**"])

    def test_bad_yaml_is_an_error(self):
        for text in ("tests:\n  groups:\n    a:\n      paths: [x\n", "tests:\n\tgroups: 1\n"):
            with self.assertRaises((gi.YamlError, KeyError, TypeError)):
                gi.load_map(text)

    def test_scanner_missing_key_refused(self):
        text = "tests:\n  groups:\n    a:\n      paths: [x/]\n      scanners:\n        - name: n\n          test: t\n"
        with self.assertRaises(gi.YamlError):
            gi.load_map(text)

    def test_the_real_map_parses(self):
        path = HERE.parent / "nucleos.tests.yaml"
        groups, _, full = gi.load_map(path.read_text(encoding="utf8"))
        self.assertIn("core", groups)
        self.assertIn("scripts/gate-diff.sh", full)


class Globs(unittest.TestCase):
    def test_forms(self):
        self.assertTrue(gi.matcher("core/")("core/src/a.rs"))
        self.assertFalse(gi.matcher("core/")("core2/a.rs"))
        self.assertTrue(gi.matcher("Cargo.toml")("Cargo.toml"))
        self.assertTrue(gi.matcher("core/src")("core/src/a.rs"))
        self.assertFalse(gi.matcher("core/src")("core/srcx/a.rs"))
        self.assertTrue(gi.matcher("shell/src/**/*.css")("shell/src/a/b/c.css"))
        self.assertTrue(gi.matcher("shell/src/**/*.css")("shell/src/c.css"))
        self.assertFalse(gi.matcher("shell/src/**/*.css")("shell/src/c.ts"))
        self.assertTrue(gi.matcher("scripts/test-*.py")("scripts/test-x.py"))
        self.assertFalse(gi.matcher("scripts/test-*.py")("scripts/sub/test-x.py"))
        self.assertTrue(gi.matcher("**")("anything/at/all"))


class NameStatus(unittest.TestCase):
    def test_parse(self):
        got = gi.parse_name_status("M\ta.rs\nA\tb.rs\nD\tc.rs\nR087\told.rs\tnew.rs\nC100\tx\ty\n")
        self.assertEqual([(c.status, c.path) for c in got],
                         [("M", "a.rs"), ("A", "b.rs"), ("D", "c.rs"), ("R", "old.rs"), ("R", "new.rs"),
                          ("A", "y")])


class Layers(unittest.TestCase):
    def test_l0_branch_side_disjoint(self):
        v = run([ch("M", "shell/src/a.ts")], [ch("M", "core/src/a.rs")])
        self.assertEqual(v["core"]["verdict"], gi.INDEPENDENT)
        self.assertEqual(v["core"]["layer"], "L0")
        self.assertEqual(v["shell"]["verdict"], gi.INDEPENDENT)

    def test_l0_master_side_disjoint(self):
        v = run([ch("M", "core/src/a.rs")], [ch("M", "shell/src/a.ts")])
        self.assertEqual(v["core"]["verdict"], gi.INDEPENDENT)

    def test_both_touch_without_scanner_is_unknown(self):
        v = run([ch("M", "core/src/a.rs")], [ch("M", "core/src/b.rs")])
        self.assertEqual(v["core"]["verdict"], gi.UNKNOWN)
        self.assertEqual(v["shell"]["verdict"], gi.INDEPENDENT)

    def test_l1_migrations_both_sides(self):
        v = run([ch("A", "core/migrations/0425_a.sql")], [ch("A", "core/migrations/0426_b.sql")])
        self.assertEqual(v["core"]["verdict"], gi.AFFECTED)
        self.assertEqual(v["core"]["layer"], "L1")
        self.assertEqual([s["name"] for s in v["core"]["scanners"]], ["migrations"])
        self.assertFalse(v["core"]["exhaustive"])

    def test_l1_needs_both_sides(self):
        v = run([ch("A", "core/migrations/0425_a.sql")], [ch("M", "core/src/b.rs")])
        self.assertEqual(v["core"]["verdict"], gi.UNKNOWN)

    def test_structural_input_ignores_plain_edits(self):
        edit = run([ch("M", "core/src/a.rs")], [ch("M", "core/src/b.rs")])
        self.assertEqual(edit["core"]["verdict"], gi.UNKNOWN)
        added = run([ch("A", "core/src/a.rs")], [ch("D", "core/src/b.rs")])
        self.assertEqual(added["core"]["verdict"], gi.AFFECTED)
        self.assertEqual(added["core"]["scanners"][0]["name"], "module-map")

    def test_module_map_file_edit_on_both_sides(self):
        v = run([ch("M", "core/MODULE_MAP.md")], [ch("M", "core/MODULE_MAP.md")])
        self.assertEqual(v["core"]["verdict"], gi.AFFECTED)

    def test_shell_css(self):
        v = run([ch("M", "shell/src/a.css")], [ch("A", "shell/src/b/c.css")])
        self.assertEqual(v["shell"]["verdict"], gi.AFFECTED)
        self.assertEqual(v["shell"]["scanners"][0]["name"], "phone-css")
        self.assertEqual(v["core"]["verdict"], gi.INDEPENDENT)

    def test_yaml_scanners_override_the_seed(self):
        v = run([ch("M", "extra/lists/a")], [ch("M", "extra/lists/b")])
        self.assertEqual(v["extra"]["verdict"], gi.AFFECTED)
        self.assertEqual(v["extra"]["scanners"][0]["name"], "lists")

    def test_yaml_edit_is_global_unknown(self):
        v = run([ch("M", "nucleos.tests.yaml")], [ch("M", "docs/a.md")])
        self.assertTrue(all(x["verdict"] == gi.UNKNOWN for x in v.values()))
        self.assertEqual({x["layer"] for x in v.values()}, {"global"})

    def test_unowned_file_touches_every_group(self):
        v = run([ch("M", "mystery/file.bin")], [ch("M", "core/src/a.rs")])
        self.assertEqual(v["core"]["verdict"], gi.UNKNOWN)
        self.assertEqual(v["shell"]["verdict"], gi.INDEPENDENT)  # master side never touches shell
        both = run([ch("M", "mystery/x")], [ch("M", "mystery/y")])
        self.assertTrue(all(x["verdict"] == gi.UNKNOWN for x in both.values()))

    def test_no_test_file_touches_nothing(self):
        v = run([ch("M", "docs/a.md")], [ch("M", "docs/b.md")])
        self.assertTrue(all(x["verdict"] == gi.INDEPENDENT for x in v.values()))

    def test_full_sweep_file_touches_every_group(self):
        v = run([ch("M", "scripts/gates.sh")], [ch("M", "shell/a.ts"), ch("M", "core/a.rs")])
        self.assertEqual(v["core"]["verdict"], gi.UNKNOWN)
        self.assertEqual(v["shell"]["verdict"], gi.UNKNOWN)

    def test_independent_is_only_ever_from_l0(self):
        v = run([ch("A", "core/migrations/0425_a.sql")], [ch("A", "core/migrations/0426_b.sql")])
        for x in v.values():
            if x["verdict"] == gi.INDEPENDENT:
                self.assertEqual(x["layer"], "L0")


class CrateClosure(unittest.TestCase):
    def info(self, targets):
        return {"targets": targets, "crates": []}

    def test_gate_diff_target_widens_touch(self):
        # master only edits shell/, but gate-diff says the master delta also gates core.
        crate = {"b": self.info(["core"]), "m": self.info(["shell", "core"])}
        v = run([ch("M", "core/src/a.rs")], [ch("M", "shell/src/a.ts")], crate_info=crate)
        self.assertEqual(v["core"]["verdict"], gi.UNKNOWN)

    def test_gate_diff_agreeing_keeps_independence(self):
        crate = {"b": self.info(["core"]), "m": self.info(["shell"])}
        v = run([ch("M", "core/src/a.rs")], [ch("M", "shell/src/a.ts")], crate_info=crate)
        self.assertEqual(v["core"]["verdict"], gi.INDEPENDENT)

    def test_dry_run_failure_is_unknown(self):
        v = run([ch("M", "core/src/a.rs")], [ch("M", "shell/src/a.ts")], crate_info={"error": "boom"})
        self.assertTrue(all(x["verdict"] == gi.UNKNOWN for x in v.values()))

    def test_gate_diff_hook_reads_a_path_file(self):
        text = (HERE / "gate-diff.sh").read_text(encoding="utf8")
        self.assertIn("NUCLEOS_GATE_PATHS_FILE", text)


class UnreadableMap(unittest.TestCase):
    def test_parse_failure_is_global_unknown(self):
        with tempfile.TemporaryDirectory() as d:
            y = Path(d) / "t.yaml"
            y.write_text("tests:\n  groups: [oops\n", encoding="utf8")
            v = gi.classify_repo(d, [ch("M", "a")], [ch("M", "b")], str(y), use_gate_diff=False)
        self.assertEqual(v["*"]["verdict"], gi.UNKNOWN)

    def test_missing_map_is_global_unknown(self):
        with tempfile.TemporaryDirectory() as d:
            v = gi.classify_repo(d, [], [], os.path.join(d, "none.yaml"), use_gate_diff=False)
        self.assertEqual(v["*"]["verdict"], gi.UNKNOWN)


class Log(unittest.TestCase):
    def test_appends_one_line_per_group(self):
        verdicts = {"core": {"verdict": "affected", "layer": "L1", "reason": "r",
                             "scanners": [{"name": "migrations", "test": "t"}]},
                    "shell": {"verdict": "independent", "layer": "L0", "reason": "r"}}
        with tempfile.TemporaryDirectory() as d:
            p = os.path.join(d, "sub", "log.jsonl")
            self.assertEqual(gi.log_verdicts(p, verdicts, "mb", "br", "ma"), 2)
            self.assertEqual(gi.log_verdicts(p, verdicts, "mb", "br", "ma"), 2)
            lines = [json.loads(x) for x in Path(p).read_text(encoding="utf8").splitlines()]
        self.assertEqual(len(lines), 4)
        core = [x for x in lines if x["group"] == "core"][0]
        self.assertEqual((core["base"], core["branch"], core["master"]), ("mb", "br", "ma"))
        self.assertEqual((core["layer"], core["verdict"], core["scanners"]), ("L1", "affected", ["migrations"]))

    def test_unwritable_log_never_raises(self):
        with tempfile.TemporaryDirectory() as d:
            self.assertEqual(gi.log_verdicts(d, {"core": {"verdict": "unknown", "layer": "L1"}}), 0)

    def test_path_precedence(self):
        old = {k: os.environ.pop(k, None) for k in ("NUCLEOS_GATE_IMPACT_LOG", "NUCLEOS_DATA_DIR")}
        try:
            os.environ["NUCLEOS_DATA_DIR"] = "/data"
            self.assertEqual(gi.default_log_path(), os.path.join("/data", "gate-impact.jsonl"))
            os.environ["NUCLEOS_GATE_IMPACT_LOG"] = "/x/y.jsonl"
            self.assertEqual(gi.default_log_path(), "/x/y.jsonl")
        finally:
            for k, v in old.items():
                os.environ.pop(k, None)
                if v is not None:
                    os.environ[k] = v


if __name__ == "__main__":
    unittest.main()
