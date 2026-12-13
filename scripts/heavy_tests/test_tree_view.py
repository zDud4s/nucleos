#!/usr/bin/env python3
"""Tests for the TREES screen (`scripts/tree_view.py`): rendered from fake overview and node
JSON, no network and no daemon. Covers nesting and connectors, status icons, ctx percent, the
waiting-on-you tag, the unreachable-daemon line, collapsed finished trees and the broker-job
match on a leaf.
"""

from __future__ import annotations

import importlib.util
import re
import sys
import time
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


W = _load("heavy_watch_for_tree_tests", ROOT / "scripts" / "heavy_watch.py")
T = _load("tree_view_under_test", ROOT / "scripts" / "tree_view.py")
T.HW = W

ANSI = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
NOW = time.time()


def iso(ago_s: float) -> str:
    t = time.gmtime(NOW - ago_s)
    return time.strftime("%Y-%m-%dT%H:%M:%S", t) + ".000000000+00:00"


def plain(lines) -> list[str]:
    return [ANSI.sub("", l) for l in lines]


def tree(tid, state="open", branches=("building",), waiting=0, usd=1.0, ago=60, timeline=()):
    return {"id": tid, "title": tid + " - long goal text", "title_is_fallback": True, "state": state,
            "created_at": iso(ago), "cost": {"runs": 1, "usd": usd}, "waiting_on_owner": bool(waiting),
            "waiting": [{"decision_id": str(i)} for i in range(waiting)],
            "branches": [{"name": f"b{i}", "state": s} for i, s in enumerate(branches)],
            "timeline": list(timeline)}


def node(nid, parent, title, kind, status, **kw):
    return {"id": nid, "parent_id": parent, "depth": 0 if parent is None else 1, "kind": kind,
            "title": title, "status": status, "updated_at": iso(5), **kw}


NODES = [
    node("r", None, "root", "root", "running"),
    node("a", "r", "topicos-api", "leaf", "running", budget_tokens=200_000, context_peak=122_000),
    node("b", "r", "topicos-ui", "leaf", "done"),
    node("c", "r", "topicos-docs", "leaf", "planned"),
]


def snap(trees, nodes=None, error=None):
    return {"url": "http://127.0.0.1:8791", "overview": trees, "nodes": nodes or {}, "error": error}


class TreeViewTests(unittest.TestCase):
    def render(self, s, jobs=None, cols=120, rows=40, ui=None):
        return plain(T.render_trees(s, cols, rows, jobs, NOW, ui))

    def test_nesting_connectors_and_icons(self):
        out = self.render(snap([tree("t1", waiting=2, usd=4.1)], {"t1": NODES}))
        text = "\n".join(out)
        self.assertIn("[b] broker   [t] trees", out[0])
        self.assertRegex(text, r"TREES 1 +· +1 running +· +0 waiting on you +· +0 finished +· +2 open questions")
        self.assertIn("RUNNING (1)", text)
        self.assertNotIn("WAITING ON YOU", text)
        self.assertRegex(text, r"▾ t1 +1/3 +\$4\.10")
        self.assertRegex(text, r"├ ● topicos-api +running +\d+s")
        self.assertRegex(text, r"├ ○ topicos-docs +planned")
        self.assertRegex(text, r"└ ✓ 1 done")
        self.assertNotIn("topicos-ui", text)  # a done leaf is only counted

    def test_ctx_percent_only_with_budget_and_peak(self):
        out = "\n".join(self.render(snap([tree("t1")], {"t1": NODES})))
        self.assertIn("ctx 61%", out)
        self.assertNotIn("ctx 61%", [l for l in out.split("\n") if "topicos-docs" in l][0])

    def test_children_of_an_orchestrator_nest_below_it(self):
        nodes = [node("r", None, "root", "root", "running"),
                 node("o", "r", "orch", "orchestrator", "running"),
                 node("l1", "o", "leaf1", "leaf", "planned"),
                 node("l2", "o", "leaf2", "leaf", "failed"),
                 node("l3", "o", "leaf3", "leaf", "running")]
        out = self.render(snap([tree("t1")], {"t1": nodes}))
        text = "\n".join(out)
        self.assertRegex(text, r"└ ● orch +orch +running")
        self.assertRegex(text, r"\s{2}├ ○ leaf1")
        self.assertRegex(text, r"\s{2}├ ✗ leaf2")

    def test_no_leaf_kind_cell_and_running_tree_has_no_state_word(self):
        text = "\n".join(self.render(snap([tree("t1")], {"t1": NODES})))
        self.assertNotIn("leaf", text)
        self.assertNotIn("running   ", text.split("\n")[2])  # the header
        failed = [node("r", None, "root", "root", "running"), node("a", "r", "x", "leaf", "failed"),
                  node("b", "r", "y", "leaf", "running")]
        self.assertRegex("\n".join(self.render(snap([tree("t2")], {"t2": failed}))), r"▾ t2 +failed")

    def test_colours_follow_status(self):
        raw = "\n".join(T.render_trees(snap([tree("t1")], {"t1": NODES}), 120, 40, None, NOW))
        self.assertIn(f"{W.CYAN}●", raw)
        self.assertIn(f"{W.GREEN}✓", T.icon("done"))
        self.assertIn(f"{W.DIM}○", raw)
        self.assertIn(f"{W.YELLOW}", T.icon("blocked"))
        self.assertIn(f"{W.RED}", T.icon("failed"))

    def test_waiting_tag_is_yellow_and_absent_when_not_waiting(self):
        raw = "\n".join(T.render_trees(snap([tree("t1", waiting=1)], {"t1": NODES}), 120, 40, None, NOW))
        self.assertIn(f"{W.YELLOW}1 open questions", raw)
        out = "\n".join(self.render(snap([tree("t1")], {"t1": NODES})))
        self.assertIn("0 open questions", out)
        self.assertNotIn("WAITING ON YOU", out)

    def test_unreachable_daemon_is_one_dim_line(self):
        err = "daemon not reachable at http://127.0.0.1:8791"
        raw = T.render_trees(snap(None, error=err), 120, 20, None, NOW)
        self.assertEqual(len(raw), 2)
        self.assertEqual(raw[1], f"{W.DIM}{err}{W.RESET}")

    def test_finished_trees_collapse_after_the_open_ones_and_old_ones_vanish(self):
        trees = [tree("fin", state="finished", branches=("merged",), usd=2.5, ago=1800),
                 tree("old", state="finished", branches=("merged",), ago=5 * 3600),
                 tree("stale", branches=("parked",), waiting=3, ago=30 * 3600),
                 tree("live", ago=10)]
        out = self.render(snap(trees, {"live": NODES}))
        text = "\n".join(out)
        self.assertRegex(text, r"TREES 4 +· +1 running +· +1 waiting on you +· +2 finished +· +3 open questions")
        self.assertLess(text.index("▾ live"), text.index("▸ fin"))
        self.assertRegex(text, r"▸ fin +finished +\$2\.50")
        self.assertNotIn("▸ old", text)
        self.assertIn("+1 older", text)
        self.assertIn("? stale", text)  # parked for good, but the owner still owes it an answer

    def test_timeline_keeps_a_finished_tree_recent(self):
        t = tree("tl", state="finished", branches=("merged",), ago=9 * 3600,
                 timeline=[{"at": iso(600)}])
        self.assertIn("▸ tl", "\n".join(self.render(snap([t]))))

    def test_long_output_is_cut_to_rows_and_clipped_to_cols(self):
        many = [tree(f"t{i}") for i in range(30)]
        out = self.render(snap(many), cols=30, rows=10)
        self.assertEqual(len(out), 10)
        self.assertRegex(out[-1], r"… \d+ running below")
        self.assertTrue(all(len(l) <= 30 for l in out))

    def test_job_matches_leaf_by_agent_or_worktree_name(self):
        job = {"kind": "nextest 4 crates", "phase": "test", "pct": 80, "elapsed": "37m", "failed": 1,
               "agent": None, "session": None, "worktree": "t1-topicos-api"}
        out = self.render(snap([tree("t1")], {"t1": NODES}), [job])
        line = [l for l in out if "topicos-api" in l][0]
        self.assertIn("nextest 4 crates · test 80% · 37m · 1 failed", line)
        by_agent = dict(job, worktree="elsewhere", agent="leaf-a")
        line = [l for l in self.render(snap([tree("t1")], {"t1": NODES}), [by_agent]) if "topicos-api" in l][0]
        self.assertIn("nextest 4 crates", line)
        other = dict(job, worktree="elsewhere")
        out = "\n".join(self.render(snap([tree("t1")], {"t1": NODES}), [other]))
        self.assertNotIn("nextest", out)
        wide = "\n".join(self.render(snap([tree("t1")], {"t1": NODES}), [other], cols=200))
        self.assertIn("BROKER  jobs 1", wide)  # unmatched jobs still show in the side summary

    def test_poller_reports_unreachable_and_keeps_old_data(self):
        client = mock.Mock(url="http://127.0.0.1:1")
        client.get.side_effect = ConnectionRefusedError()
        p = T.Poller(client)
        p._set(overview=[tree("t1")])
        p.poll_overview()
        s = p.snapshot()
        self.assertEqual(s["error"], "daemon not reachable at http://127.0.0.1:1 (ConnectionRefusedError)")
        self.assertEqual(s["error_kind"], "down")
        self.assertEqual(len(s["overview"]), 1)

    def test_poller_timeout_is_slow_not_unreachable_and_keeps_old_data(self):
        for exc in (TimeoutError(), T.urllib.error.URLError(TimeoutError())):
            client = mock.Mock(url="http://127.0.0.1:1")
            client.get.side_effect = exc
            p = T.Poller(client)
            p._set(overview=[tree("t1")])
            p.poll_overview()
            s = p.snapshot()
            self.assertEqual(s["error_kind"], "slow")
            self.assertIn("daemon slow: /trees/overview timed out after", s["error"])
            self.assertNotIn("not reachable", s["error"])
            self.assertEqual(len(s["overview"]), 1)

    def test_poller_success_clears_the_error(self):
        client = mock.Mock(url="u")
        client.get.return_value = {"trees": [tree("t1")]}
        p = T.Poller(client)
        p._set(error="daemon slow", error_kind="slow")
        p.poll_overview()
        s = p.snapshot()
        self.assertIsNone(s["error"])
        self.assertIsNotNone(s["overview_at"])

    def test_node_failures_never_set_the_daemon_error(self):
        client = mock.Mock(url="u")
        client.get.side_effect = TimeoutError()
        p = T.Poller(client)
        p._set(overview=[tree("t1")])
        p.poll_nodes()
        self.assertIsNone(p.snapshot()["error"])

    def test_status_before_first_overview_is_loading_with_elapsed_seconds(self):
        s = dict(snap(None), started_at=NOW - 42)
        self.assertEqual(T.status_lines(s, NOW), ["loading trees… (overview takes ~3 min) 42s"])
        out = self.render(s)
        self.assertIn("loading trees…", out[1])

    def test_status_slow_without_snapshot_says_slow_and_keeps_loading(self):
        s = dict(snap(None, error="daemon slow: /trees/overview timed out after 300s, retrying"),
                 error_kind="slow", started_at=NOW - 310)
        lines = T.status_lines(s, NOW)
        self.assertEqual(len(lines), 2)
        self.assertIn("daemon slow", lines[0])
        self.assertIn("loading trees…", lines[1])

    def test_status_refused_says_not_reachable_and_no_loading(self):
        s = dict(snap(None, error="daemon not reachable at u (ConnectionRefusedError)"),
                 error_kind="down", started_at=NOW - 5)
        self.assertEqual(T.status_lines(s, NOW), ["daemon not reachable at u (ConnectionRefusedError)"])

    def test_status_keeps_the_stale_snapshot_with_an_age_note(self):
        s = dict(snap([tree("t1")], {"t1": NODES}, error="daemon slow: /trees/overview timed out "
                      "after 300s, retrying"), error_kind="slow", overview_at=NOW - 125)
        lines = T.status_lines(s, NOW)
        self.assertEqual(len(lines), 1)
        self.assertIn("daemon slow", lines[0])
        self.assertIn("showing snapshot from 2m", lines[0])
        out = "\n".join(self.render(s))
        self.assertIn("topicos-api", out)  # the trees are still drawn

    def test_status_is_empty_when_all_is_well(self):
        self.assertEqual(T.status_lines(dict(snap([tree("t1")]), overview_at=NOW), NOW), [])

    def test_poller_reads_nodes_of_active_trees_through_the_root_id(self):
        client = mock.Mock(url="u")
        client.get.side_effect = lambda path, timeout=1.0: (
            {"root_node_id": "r"} if path == "/trees/t1" else {"nodes": NODES})
        p = T.Poller(client)
        p._set(overview=[tree("t1"), tree("done", state="finished", branches=("merged",))])
        p.poll_nodes()
        self.assertEqual(list(p.snapshot()["nodes"]), ["t1"])
        client.get.assert_any_call("/nodes/tree/r?view=brief", T.NODES_TIMEOUT)

    def test_tabs_bold_the_active_screen(self):
        self.assertIn(f"{W.BOLD}[t] trees", T.tabs("trees"))
        self.assertIn(f"{W.BOLD}[b] broker", T.tabs("broker"))

    def test_keys_are_ignored_without_a_tty(self):
        with mock.patch.object(sys.stdin, "isatty", return_value=False):
            with T.Keys() as keys:
                self.assertIsNone(keys.read())


def leafnodes(*specs):
    """(title, status, age_s) leaves under a root."""
    out = [node("r", None, "root", "root", "running")]
    for i, (title, status, age) in enumerate(specs):
        out.append(node(f"n{i}", "r", title, "leaf", status, updated_at=iso(age)))
    return out


def gated(t, status=None, failure=None, green=1, total=3):
    t["branches"][0]["gates"] = {"total": total, "green": green, "last_status": status,
                                 "last_failure": failure}
    return t


def ask(t, question="should I go on?", secs=3600, branch="b0", node_id=None):
    t["waiting_on_owner"] = True
    t["waiting"] = [{"decision_id": "d1", "question": question, "wait_secs": secs, "branch": branch,
                     "node_id": node_id}]
    return t


class AttentionTests(unittest.TestCase):
    def lines(self, trees, nodes, cols=120, rows=60, jobs=None, ui=None):
        return plain(T.render_trees(snap(trees, nodes), cols, rows, jobs, NOW, ui))

    def test_attention_order_waiting_then_problem_then_rest(self):
        ok = leafnodes(("a", "running", 30))
        bad = leafnodes(("a", "failed", 30), ("b", "running", 30))
        trees = [tree("calm", ago=10), tree("red", ago=20), tree("ask", ago=900)]
        ask(trees[2])
        text = "\n".join(self.lines(trees, {"calm": ok, "red": bad, "ask": ok}))
        self.assertLess(text.index("▾ ask"), text.index("▾ red"))
        self.assertLess(text.index("▾ red"), text.index("▾ calm"))

    def test_stale_leaf_and_failing_gate_count_as_problems(self):
        old = leafnodes(("a", "running", 50 * 60))
        trees = [tree("calm", ago=10), tree("stale", ago=500), gated(tree("gate", ago=600), "red", "boom")]
        text = "\n".join(self.lines(trees, {"calm": leafnodes(("a", "running", 30)), "stale": old,
                                             "gate": leafnodes(("a", "running", 30))}))
        self.assertLess(text.index("▾ stale"), text.index("▾ calm"))
        self.assertLess(text.index("▾ gate"), text.index("▾ calm"))

    def test_done_leaves_collapse_into_one_row_with_progress(self):
        nodes = leafnodes(("d1", "done", 5), ("d2", "done", 5), ("d3", "done", 5), ("r1", "running", 5))
        out = self.lines([tree("t1")], {"t1": nodes})
        text = "\n".join(out)
        self.assertRegex(text, r"▾ t1 +3/4")
        self.assertRegex(text, r"└ ✓ 3 done")
        self.assertNotIn("d1", text)
        alldone = T.node_lines(tree("t2"), leafnodes(("d1", "done", 5), ("d2", "done", 5)), [], NOW, 120,
                               collapse=True)
        self.assertEqual([plain([l])[0] for l in alldone if "done" in l], ["  └ ✓ 2 done"])

    def test_node_age_column_is_sized_to_the_ages_on_screen(self):
        none = T.node_lines(tree("t1"), leafnodes(("a", "planned", 5), ("b", "planned", 5)), [], NOW, 120,
                            collapse=True)
        self.assertTrue(all(l.endswith("planned") for l in plain(none)))  # no blank age column
        some = plain(T.node_lines(tree("t1"), leafnodes(("a", "running", 5), ("b", "running", 90 * 60)),
                                  [], NOW, 120, collapse=True))
        gap = [len(l) - len(l.rstrip()) for l in some]
        self.assertEqual(gap, [0, 0])
        self.assertEqual(len(some[0]), len(some[1]))  # ages right-aligned to the longest one

    def test_done_orchestrator_subtree_collapses_but_open_one_stays(self):
        nodes = [node("r", None, "root", "root", "running"),
                 node("o", "r", "orch", "orchestrator", "running"),
                 node("m", "o", "mid", "orchestrator", "done"),
                 node("g", "m", "deep-done", "leaf", "done"),
                 node("l", "o", "live", "leaf", "running")]
        text = "\n".join(self.lines([tree("t1")], {"t1": nodes}))
        self.assertIn("live", text)
        self.assertNotIn("deep-done", text)
        self.assertRegex(text, r"✓ 1 done")

    def test_stale_colouring_thresholds_and_job_counts_as_activity(self):
        nodes = leafnodes(("fresh", "running", 14 * 60), ("warm", "running", 15 * 60 + 30),
                          ("cold", "running", 45 * 60 + 30))
        raw = T.render_trees(snap([tree("t1")], {"t1": nodes}), 120, 40, None, NOW)
        def line(name):
            return [l for l in raw if name in l][0]
        self.assertIn("14m", plain([line("fresh")])[0])
        self.assertNotIn(W.YELLOW, line("fresh"))
        self.assertIn(f"{W.YELLOW}15m", line("warm"))
        self.assertIn(f"{W.RED}45m", line("cold"))
        job = {"kind": "nextest", "phase": "test", "pct": 5, "elapsed": "1m", "failed": 0,
               "agent": None, "session": None, "worktree": "t1-cold"}
        raw = T.render_trees(snap([tree("t1")], {"t1": nodes}), 120, 40, [job], NOW)
        self.assertNotIn(f"{W.RED}45m", line("cold"))

    def test_age_falls_back_to_the_branch_timeline(self):
        t = tree("t1")
        t["branches"][0]["name"] = "a"
        t["branches"][0]["timeline"] = [{"at": iso(120)}, {"at": iso(7200)}]
        n = node("n0", "r", "a", "leaf", "running")
        del n["updated_at"]
        self.assertAlmostEqual(T.node_age(n, t, NOW), 120, delta=2)

    def test_headers_align_across_trees(self):
        trees = [tree("short", usd=1.5), ask(tree("a-much-longer-tree-name", usd=123.4))]
        nodes = {"short": leafnodes(("a", "running", 5)), "a-much-longer-tree-name": leafnodes(("a", "running", 5))}
        out = self.lines(trees, nodes)
        heads = [l for l in out if l.startswith("▾")]
        self.assertEqual(len(heads), 2)
        short = [h for h in heads if "short" in h][0]
        long_ = [h for h in heads if "longer" in h][0]
        self.assertEqual(short.index("0/1"), long_.index("0/1"))
        self.assertEqual(short.index("$1.50") + len("$1.50"), long_.index("$123.40") + len("$123.40"))

    def test_gate_marker_red_or_dim_count(self):
        bad = gated(tree("bad"), "red", "boom")
        good = gated(tree("good"), "green")
        nodes = {"bad": leafnodes(("a", "running", 5)), "good": leafnodes(("a", "running", 5))}
        raw = T.render_trees(snap([bad, good], nodes), 120, 40, None, NOW)
        self.assertIn(f"{W.RED}gate ✗ b0", "\n".join(raw))
        self.assertIn(f"{W.DIM}gates 1/3", "\n".join(raw))
        self.assertNotIn("gates", plain([l for l in raw if "bad" in l][0])[0].replace("gate ✗", ""))

    def test_gates_cell_is_empty_without_any_status(self):
        t = gated(tree("t1"), None, green=0, total=29)
        out = self.lines([t], {"t1": leafnodes(("a", "running", 5))})
        self.assertNotIn("gates", "\n".join(out))

    def test_leaf_waiting_on_the_owner_is_not_stale(self):
        t = tree("t1", branches=("building", "parked"))
        t["branches"][0]["name"], t["branches"][1]["name"] = "quiet", "parked-one"
        ask(t, branch="x")
        t["waiting"][0]["node_id"] = "n2"
        nodes = leafnodes(("quiet", "running", 50 * 60), ("parked-one", "running", 50 * 60),
                          ("named", "running", 50 * 60))
        raw = T.render_trees(snap([t], {"t1": nodes}), 120, 40, None, NOW)
        line = lambda name: [l for l in raw if name in l][0]  # noqa: E731
        self.assertIn(f"{W.RED}50m", line("quiet"))
        for name in ("parked-one", "named"):
            age = "1h00" if name == "named" else "50m"  # a named leaf shows how long the owner kept it
            self.assertRegex(plain([line(name)])[0], r"\? +" + name + r" +waiting +" + age)
            self.assertIn(f"{W.YELLOW}?", line(name))
            self.assertIn(f"{W.DIM}{age}", line(name))
            self.assertNotIn(f"{W.RED}50m", line(name))

    def test_wide_panel_sits_right_after_the_content(self):
        t = ask(tree("t1"), "word " * 80)
        out = self.lines([t], {"t1": leafnodes(("a", "running", 5))}, cols=200)
        head = [l for l in out if l.startswith("▾")][0]
        self.assertLess(head.index(" │ "), 70)

    def test_waiting_question_is_a_dim_truncated_line(self):
        t = ask(tree("t1"), "word " * 80)
        raw = T.render_trees(snap([t], {"t1": leafnodes(("a", "running", 5))}), 80, 40, None, NOW)
        q = [l for l in raw if plain([l])[0].startswith("  ? ")][0]
        self.assertTrue(q.startswith(W.DIM))
        self.assertTrue(plain([q])[0].startswith("  ? b0: word"))
        self.assertTrue(plain([q])[0].endswith("1h00"))
        self.assertLessEqual(len(plain([q])[0]), 80)

    def test_long_running_list_at_200_cols_is_single_column_and_scrolls(self):
        trees = [tree(f"t{i}", ago=i) for i in range(6)]
        nodes = {t["id"]: leafnodes(("a", "running", 5), ("b", "running", 5), ("c", "running", 5))
                 for t in trees}
        out = self.lines(trees, nodes, cols=200, rows=12)
        self.assertEqual(len(out), 12)
        self.assertFalse(any(" │ " in l for l in out))
        self.assertRegex(out[-1], r"… \d+ running below")

    def test_short_list_gets_a_broker_summary_at_200_cols(self):
        job = {"kind": "nextest", "phase": "test", "pct": 5, "elapsed": "1m", "failed": 0,
               "agent": None, "session": None, "worktree": "zzz"}
        out = self.lines([tree("t1")], {"t1": NODES}, cols=200, jobs=[job])
        self.assertTrue(any("BROKER  jobs 1" in l for l in out))


class WindowsRecordTests(unittest.TestCase):
    """KEY_EVENT records -> key names, with fabricated records (no real console)."""

    def test_arrows_and_navigation_keys_map_by_virtual_key_code(self):
        for vk, name in ((0x26, "up"), (0x28, "down"), (0x21, "pgup"), (0x22, "pgdn"),
                         (0x0D, "enter"), (0x1B, "esc"), (0x08, "backspace")):
            self.assertEqual(T.record_keys(True, vk, "\x00", 1), [name])
        # the char of an arrow record is NUL or a control code: the vk wins
        self.assertEqual(T.record_keys(True, 0x28, "P", 1), ["down"])

    def test_key_up_modifiers_and_nul_make_no_key(self):
        self.assertEqual(T.record_keys(False, 0x28, "\x00", 1), [])
        self.assertEqual(T.record_keys(True, 0x10, "\x00", 1), [])  # Shift
        self.assertEqual(T.record_keys(True, 0x11, "", 1), [])

    def test_letters_and_digits_use_the_char_and_case_follows_keep_case(self):
        self.assertEqual(T.record_keys(True, 0x4A, "J", 1), ["j"])
        self.assertEqual(T.record_keys(True, 0x4A, "J", 1, keep_case=True), ["J"])
        self.assertEqual(T.record_keys(True, 0x31, "1", 1), ["1"])
        self.assertEqual(T.record_keys(True, 0xBF, "à", 1, keep_case=True), ["à"])  # typed a-grave

    def test_repeat_count_repeats_the_key(self):
        self.assertEqual(T.record_keys(True, 0x28, "\x00", 3), ["down"] * 3)
        self.assertEqual(T.record_keys(True, 0x28, "\x00", 0), ["down"])

    def test_keys_reads_a_burst_of_records_in_order_and_logs_vk_and_char(self):
        import os
        import tempfile
        fd, path = tempfile.mkstemp()
        os.close(fd)
        try:
            with mock.patch.dict(os.environ, {"HEAVY_WATCH_KEYLOG": path}):
                keys = T.Keys()
            keys.tty = True

            class Fake:
                calls = 0

                def wait(self, ms):
                    return True

                def pending(self):
                    Fake.calls += 1
                    if Fake.calls > 1:
                        return []
                    return [(True, 0x28, "\x00", 1), (False, 0x28, "\x00", 1), (True, 0x28, "\x00", 1),
                            (True, 0x26, "\x00", 1), (True, 0x51, "q", 1)]
            keys._win = Fake()
            self.assertEqual(keys.read_all(), ["down", "down", "up", "q"])
            text = open(path, encoding="utf-8").read()
            self.assertIn("vk=0x28", text)
            self.assertIn("'q'", text)
            self.assertEqual(keys.wait_keys(0.05), [])  # nothing pending: returns at the deadline
        finally:
            os.unlink(path)


class SelectionStepTests(unittest.TestCase):
    def press(self, ui, order, *keys):
        for k in keys:
            ui = T.handle_key(ui, k, order)
        return ui

    def test_each_key_steps_exactly_one_item(self):
        order = [f"i{n}" for n in range(8)]
        ui = {"screen": "list", "sel": "i3"}
        self.assertEqual(self.press(ui, order, "down")["sel"], "i4")
        self.assertEqual(self.press(ui, order, "up")["sel"], "i2")
        self.assertEqual(self.press(ui, order, "down", "down", "up")["sel"], "i4")

    def test_selection_follows_the_id_across_a_reorder_then_steps_one(self):
        ui = self.press({"screen": "list", "sel": "i3"}, ["i0", "i1", "i2", "i3", "i4"], None)
        shuffled = ["i4", "i3", "i0", "i2", "i1"]
        ui = self.press(ui, shuffled, None)
        self.assertEqual(ui["sel"], "i3")
        self.assertEqual(self.press(ui, shuffled, "down")["sel"], "i0")

    def test_a_vanished_selection_moves_to_the_nearest_neighbour_not_the_top(self):
        order = ["a", "b", "c", "d", "e"]
        ui = self.press({"screen": "list", "sel": "c"}, order, None)
        ui = self.press(ui, ["a", "b", "d", "e"], None)  # c finished
        self.assertEqual(ui["sel"], "d")
        ui = self.press({"screen": "list", "sel": "e"}, order, None)
        ui = self.press(ui, ["a", "b", "c", "d"], None)  # the last one vanished: the one above
        self.assertEqual(ui["sel"], "d")
        # a neighbour that vanished too is skipped
        ui = self.press({"screen": "list", "sel": "b"}, order, None)
        ui = self.press(ui, ["a", "e"], None)
        self.assertEqual(ui["sel"], "e")

    def test_the_next_press_after_a_vanish_steps_from_the_neighbour(self):
        order = ["a", "b", "c", "d", "e"]
        ui = self.press({"screen": "list", "sel": "c"}, order, None)
        ui = self.press(ui, ["a", "b", "d", "e"], "down")
        self.assertEqual(ui["sel"], "e")


class KeyStateTests(unittest.TestCase):
    ORDER = ["a", "b", "c"]

    def step(self, state, *keys):
        for k in keys:
            state = T.handle_key(state, k, self.ORDER)
        return {k: v for k, v in state.items() if k != "_order"}  # the remembered list is not under test

    def test_selection_moves_and_clamps(self):
        s = {"screen": "list", "sel": None}
        self.assertEqual(self.step(s, None)["sel"], "a")
        self.assertEqual(self.step(s, "down", "j")["sel"], "c")
        self.assertEqual(self.step(s, "down", "down", "down", "down")["sel"], "c")
        self.assertEqual(self.step(s, "down", "up", "up", "k")["sel"], "a")

    def test_enter_opens_and_esc_or_backspace_returns(self):
        s = self.step({"screen": "list", "sel": None}, "down", "enter")
        self.assertEqual(s, {"screen": "detail", "sel": "b"})
        self.assertEqual(self.step(s, "down")["sel"], "b")  # arrows do nothing in detail
        self.assertEqual(self.step(s, "esc"), {"screen": "list", "sel": "b"})
        self.assertEqual(self.step(s, "backspace"), {"screen": "list", "sel": "b"})

    def test_selection_survives_a_reorder_by_id_and_a_vanished_tree_resets(self):
        s = T.handle_key({"screen": "list", "sel": "c"}, None, ["c", "a", "b"])
        self.assertEqual(s["sel"], "c")
        s = T.handle_key({"screen": "list", "sel": "gone"}, None, ["a"])
        self.assertEqual(s["sel"], "a")

    def test_enter_with_nothing_to_select_stays_on_the_list(self):
        out = T.handle_key({"screen": "list", "sel": None}, "enter", [])
        self.assertEqual((out["screen"], out["sel"]), ("list", None))

    def test_decode_windows_and_posix_arrows(self):
        feed = lambda *c: iter(c).__next__  # noqa: E731
        self.assertEqual(T.decode_key("\xe0", feed("H"), sequences=False), "up")
        self.assertEqual(T.decode_key("\x00", feed("P"), sequences=False), "down")
        self.assertEqual(T.decode_key("\x1b", feed("[", "A")), "up")
        self.assertEqual(T.decode_key("\x1b", feed("[", "B")), "down")
        self.assertEqual(T.decode_key("\x1b", lambda: None), "esc")
        self.assertEqual(T.decode_key("\x1b", lambda: None, sequences=False), "esc")
        self.assertEqual(T.decode_key("\r", lambda: None), "enter")
        self.assertEqual(T.decode_key("\x08", lambda: None), "backspace")
        self.assertEqual(T.decode_key("J", lambda: None), "j")

    def test_selected_header_is_marked(self):
        t = [tree("t1"), tree("t2", ago=500)]
        nodes = {"t1": leafnodes(("a", "running", 5)), "t2": leafnodes(("a", "running", 5))}
        out = plain(T.render_trees(snap(t, nodes), 120, 40, None, NOW, {"screen": "list", "sel": "t2"}))
        self.assertTrue([l for l in out if "t2" in l][0].startswith("›"))
        self.assertTrue([l for l in out if "t1" in l][0].startswith("▾"))


class DetailTests(unittest.TestCase):
    def setUp(self):
        self.t = ask(gated(tree("t1", branches=("building", "parked"), ago=3 * 3600 + 30), "red",
                           "the gate failed: " + "x" * 400), "A long question " * 12, secs=7200)
        self.nodes = [node("r", None, "root", "root", "running"),
                      node("o", "r", "orch", "orchestrator", "running", summary="orch summary"),
                      node("m", "o", "mid", "orchestrator", "running"),
                      node("d3", "m", "deep-leaf", "leaf", "running", summary="deep summary",
                           budget_tokens=100, context_peak=50, updated_at=iso(50 * 60 + 30)),
                      node("done", "r", "finished-leaf", "leaf", "done", summary="all good")]

    def render(self, rows=60, cols=120, detail=True):
        s = snap([self.t], {"t1": []})
        s["detail"] = {"id": "t1", "nodes": self.nodes, "goal": "Ship it " * 40} if detail else None
        return plain(T.render_trees(s, cols, rows, None, NOW, {"screen": "detail", "sel": "t1"}))

    def test_sections_questions_branches_and_full_depth_nodes(self):
        out = self.render()
        text = "\n".join(out)
        self.assertIn("[Esc] back", out[0])
        self.assertIn("$1.00", text)
        self.assertIn("created 3h00 ago", text)
        self.assertLessEqual(len([l for l in out if l.strip().startswith(("Ship", "it"))]), 3)
        self.assertIn("WAITING ON YOU (1)", text)
        self.assertIn(" ".join(["A long question"] * 12).strip(), " ".join(text.split()))
        self.assertRegex(text, r"b0 +building +gates 1/3 +✗ the gate failed: x+…")
        self.assertRegex(text, r"b1 +parked")
        self.assertRegex(text, r"└ ● orch +orch +running")
        self.assertRegex(text, r"deep-leaf +running +50m +ctx 50%")
        self.assertRegex(text, r"finished-leaf +done")
        self.assertIn("deep summary", text)
        self.assertIn("all good", text)
        self.assertTrue(all(len(l) <= 120 for l in out))

    def test_failure_is_one_red_line(self):
        raw = T.render_trees(dict(snap([self.t], {}), detail={"id": "t1", "nodes": self.nodes}), 120, 60,
                             None, NOW, {"screen": "detail", "sel": "t1"})
        fail = [l for l in raw if "the gate failed" in l]
        self.assertEqual(len(fail), 1)
        self.assertIn(W.RED, fail[0])

    def test_summaries_drop_first_when_the_screen_is_short(self):
        full = self.render(rows=60)
        short = self.render(rows=len(full) - 1)
        self.assertFalse(any("deep summary" in l for l in short))
        self.assertTrue(any("deep-leaf" in l for l in short))
        self.assertLessEqual(len(short), len(full) - 1)

    def test_falls_back_to_brief_nodes_before_the_detail_poll_lands(self):
        s = snap([self.t], {"t1": self.nodes})
        out = plain(T.render_trees(s, 120, 60, None, NOW, {"screen": "detail", "sel": "t1"}))
        self.assertTrue(any("deep-leaf" in l for l in out))

    def test_poller_fetches_the_full_view_of_the_selected_tree_only(self):
        client = mock.Mock(url="u")
        client.get.side_effect = lambda path, timeout=1.0: (
            {"root_node_id": "r"} if path == "/trees/t1" else {"nodes": self.nodes, "goal": "g"})
        p = T.Poller(client)
        p.poll_detail()
        self.assertIsNone(p.snapshot()["detail"])
        client.get.assert_not_called()
        p.select("t1")
        p.poll_detail()
        self.assertEqual(p.snapshot()["detail"]["goal"], "g")
        client.get.assert_any_call("/nodes/tree/r?view=full", T.NODES_TIMEOUT)



class FullQuestionTests(unittest.TestCase):
    FULL = "Which way?\n1) take the first road\n2) take the second road, which is longer"

    def _tree(self):
        t = tree("t1")
        t["waiting"] = [{"decision_id": "d1", "branch": "b0", "question": "Which way?\n1) take the fi...",
                         "wait_secs": 5}]
        return t

    def test_detail_shows_the_full_question_one_option_per_line(self):
        s = snap([self._tree()], {})
        s["questions"] = {"d1": self.FULL}
        out = plain(T.render_trees(s, 100, 40, None, NOW, {"screen": "detail", "sel": "t1"}))
        self.assertTrue(any(l.strip() == "1) take the first road" for l in out))
        self.assertTrue(any(l.strip() == "2) take the second road, which is longer" for l in out))
        self.assertFalse(any("fi..." in l for l in out))

    def test_falls_back_to_the_short_text_without_a_full_one(self):
        out = "\n".join(plain(T.render_trees(snap([self._tree()], {}), 100, 40, None, NOW,
                                              {"screen": "detail", "sel": "t1"})))
        self.assertIn("take the fi...", out)

    def test_answer_flow_uses_the_full_options(self):
        s = {"questions": {"d1": self.FULL}}
        tr = T.with_full_questions(self._tree(), s)
        st = T.handle_key({"screen": "detail", "sel": "t1"}, "a", ["t1"], tr)
        self.assertEqual(st["pick"]["options"], ["1) take the first road", "2) take the second road, which is longer"])

    def test_poller_stores_and_keeps_the_questions(self):
        client = mock.Mock(url="u")
        state = {"fail": False}

        def get(path, timeout=1.0):
            if path == "/trees/t1":
                return {"root_node_id": "r"}
            if path.startswith("/tree-decisions"):
                if state["fail"]:
                    raise OSError("down")
                return {"decisions": [{"id": "d1", "question": FullQuestionTests.FULL}]}
            return {"nodes": [], "goal": "g"}
        client.get.side_effect = get
        p = T.Poller(client)
        p.select("t1")
        p.poll_detail()
        client.get.assert_any_call("/tree-decisions?tree_id=t1", T.NODES_TIMEOUT)
        self.assertEqual(p.snapshot()["questions"], {"d1": self.FULL})
        state["fail"] = True
        p.poll_detail()
        self.assertEqual(p.snapshot()["questions"], {"d1": self.FULL})


class DetailPolishTests(unittest.TestCase):
    def test_branches_hide_dropped_dim_merged_and_blank_gates(self):
        t = tree("t1", branches=("building", "merged", "dropped", "dropped"))
        nodes = [node("r", None, "root", "root", "running"),
                 node("n", "r", "a", "leaf", "done", summary="Closed by the tree driver: x"),
                 node("m", "r", "b", "leaf", "done", summary="Real summary")]
        s = snap([t], {})
        s["detail"] = {"id": "t1", "nodes": nodes, "goal": None}
        raw = T.render_trees(s, 120, 60, None, NOW, {"screen": "detail", "sel": "t1"})
        text = "\n".join(plain(raw))
        self.assertNotRegex(text, r"b2 ")
        self.assertIn("+2 dropped", text)
        self.assertNotIn("gates", text)
        self.assertTrue([l for l in raw if "b1" in l][0].startswith(W.DIM))
        self.assertNotIn("Closed by the tree driver", text)
        self.assertIn("Real summary", text)


def waitq(question, branch="b0", secs=7200, node_id=None):
    return {"decision_id": "d", "question": question, "wait_secs": secs, "branch": branch, "node_id": node_id}


class WaitingTreeTests(unittest.TestCase):
    def lines(self, trees, nodes=None, cols=120, rows=60):
        return plain(T.render_trees(snap(trees, nodes or {}), cols, rows, None, NOW))

    def parked(self, tid, *qs):
        t = tree(tid, branches=("parked", "merged"), ago=40 * 3600)
        t["waiting"] = list(qs) or [waitq("Tree x (Finish the spec at ...")]
        t["waiting_on_owner"] = True
        return t

    def test_parked_only_tree_with_a_decision_is_shown_and_counted(self):
        out = "\n".join(self.lines([self.parked("p1"), tree("run", ago=5), tree("fin", state="finished",
                                    branches=("merged",), ago=60)], {"run": NODES}))
        self.assertRegex(out, r"TREES 3 +· +1 running +· +1 waiting on you +· +1 finished +· +1 open questions")
        self.assertIn("WAITING ON YOU (1)", out)
        self.assertRegex(out, r"\? p1 .*parked >24h: keep or drop\?")
        self.assertLess(out.index("RUNNING (1)"), out.index("WAITING ON YOU"))
        self.assertLess(out.index("WAITING ON YOU"), out.index("FINISHED (1)"))

    def test_tree_with_every_leaf_waiting_goes_in_waiting(self):
        t = ask(tree("both"), node_id="n0")
        sec = T.split_sections([t, tree("run")], NOW, lambda x: T.is_running(x, NODES if x["id"] == "run" else
                                                                           leafnodes(("a", "running", 5)), []))
        self.assertEqual([x["id"] for x in sec["waiting"]], ["both"])
        self.assertEqual([x["id"] for x in sec["running"]], ["run"])
        out = chr(10).join(self.lines([t, self.parked("p1")],{"both": leafnodes(("a", "running", 5))}))
        self.assertRegex(out, r"TREES 2 +· +0 running +· +2 waiting on you +· +0 finished")
        self.assertNotIn("RUNNING", out)

    def test_tree_with_a_running_and_a_waiting_leaf_is_running_with_its_question(self):
        out = chr(10).join(self.lines([ask(tree("both"), node_id="n0"), tree("run"), self.parked("p1")],
                                  {"both": leafnodes(("a", "running", 5), ("b", "running", 5)), "run": NODES}))
        self.assertIn("RUNNING (2)", out)
        self.assertIn("WAITING ON YOU (1)", out)
        self.assertRegex(out, r"TREES 3 +· +2 running +· +1 waiting on you +· +0 finished +· +2 open questions")
        self.assertEqual(out.count("▾ both"), 1)
        self.assertIn("  ? b0: ", out)

    def test_unloaded_nodes_fall_back_to_branch_states(self):
        out = chr(10).join(self.lines([tree("busy", branches=("building",)), tree("q", branches=("queued",)),
                                    self.parked("p1")]))
        self.assertRegex(out, r"TREES 3 +· +1 running +· +1 waiting on you +· +1 finished")

    def test_queued_branches_behind_a_parked_base_do_not_make_a_tree_running(self):
        stuck = tree("stuck", branches=("parked", "queued", "queued", "merged"))
        stuck["waiting"] = [waitq("keep or drop?")]
        stuck["waiting_on_owner"] = True
        busy = tree("busy", branches=("building", "queued"))
        self.assertFalse(T.is_active(stuck))
        self.assertTrue(T.is_active(busy))
        _, running, queue = T.list_groups(snap([stuck, busy]), [], NOW)
        self.assertEqual([t["id"] for t in running], ["busy"])
        self.assertEqual([t["id"] for t in queue], ["stuck"])
        out = "\n".join(self.lines([stuck, busy]))
        self.assertRegex(out, r"TREES 2 +· +1 running +· +1 waiting on you")

    def test_totals_cover_every_tree_even_those_cut_by_rows(self):
        trees = [self.parked(f"p{i}") for i in range(20)] + [tree("run")]
        out = self.lines(trees, rows=12)
        self.assertRegex(out[1], r"TREES 21 +· +1 running +· +20 waiting on you +· +0 finished")
        self.assertRegex(out[-1], r"… \d+ waiting below")
        self.assertEqual(len(out), 12)
        shown = len([l for l in out if l.startswith("? ")])
        self.assertEqual(int(re.search(r"… (\d+) waiting", out[-1]).group(1)), 20 - shown)

    def test_header_counts_add_up_and_agree_with_sections(self):
        trees = ([self.parked(f"p{i}", waitq("a"), waitq("b")) for i in range(4)]
                 + [ask(tree("both"), node_id="n0"), tree("run")]
                 + [tree(f"f{i}", state="finished", branches=("merged",), ago=3600 * 10 + i) for i in range(7)])
        out = "\n".join(self.lines(trees, {"both": leafnodes(("a", "running", 5)), "run": NODES}, rows=80))
        m = re.search(r"TREES (\d+) +· +(\d+) running +· +(\d+) waiting on you"
                      r" +· +(\d+) finished +· +(\d+) open questions", out)
        total, a, w, f, q = map(int, m.groups())
        self.assertEqual(a + w + f, total)
        self.assertEqual(total, len(trees))
        self.assertEqual((a, w, f, q), (1, 5, 7, 9))
        self.assertIn(f"RUNNING ({a})", out)
        self.assertIn(f"WAITING ON YOU ({w})", out)
        self.assertIn(f"FINISHED ({f})", out)
        rows_ = out.split("\n")
        tally = rows_[next(n for n, l in enumerate(rows_) if "WAITING ON YOU" in l) + 1]
        self.assertEqual(sum(int(n) for n in re.findall(r"(\d+)(?: ·|$)", tally.strip())), q)

    def test_scroll_notes_name_what_is_hidden(self):
        trees = ([self.parked(f"p{i:02}", waitq("a", secs=5000 + i)) for i in range(30)]
                 + [tree(f"f{i}", state="finished", branches=("merged",), ago=60 + i) for i in range(10)])
        out = self.lines(trees, rows=14)
        self.assertRegex(out[-1], r"^… \d+ waiting · \d+ finished below$")

    def test_classified_reasons(self):
        c = lambda q: T.classify_question(q)[1]  # noqa: E731
        self.assertEqual(c("The gate of branch x failed after 4 automatic fixes and a rescue run; last findings: =="),
                         "gate red after 4 fixes")
        self.assertEqual(c("The gate of branch x failed after 4 automatic fixes; FAIL core: fmt, shell: tsc, x: y"),
                         "gate red after 4 fixes: core: fmt, shell: tsc")
        self.assertEqual(c("Branch a cannot merge into s: it changed files outside its declared paths [x]"),
                         "changed files outside its paths")
        self.assertEqual(c("node 1 of branch x reported blocked; how? Blocked reason: waits-for: tree/spec-abc"),
                         "blocked: waits for tree/spec-abc")
        self.assertEqual(c("node 1 of branch x reported blocked; (3) a resource is missing"),
                         "blocked: needs approval")
        self.assertEqual(c("node 1 of branch x reported blocked; how should it go on?"), "blocked")
        self.assertEqual(c("Tree t has had only parked branches for over 24 hours"), "parked >24h: keep or drop?")
        self.assertEqual(c("merging spec/a into the branch to catch it up failed: boom"), "merge into branch failed")
        self.assertEqual(c("x" * 100), "x" * 59 + "…")
        self.assertEqual(c("node 5e94bae7-7cd7-4fbb-b956-06c403fa81a4 of branch root en..."), "node needs a decision")
        self.assertEqual(c("The gate of branch d waited 5 h in total on infrastructure"),
                         "gate gave up waiting for the build machine")
        self.assertEqual(c("Tree t1 (Finish the spec at ..."), "tree needs an answer")

    def test_list_shows_reasons_not_node_ids_max_three_then_more(self):
        qs = [waitq("node 6f1c-uuid of branch b reported blocked; how should it go on? waits-for: tree/x", f"b{i}",
                    3600 * (i + 1)) for i in range(5)]
        out = "\n".join(self.lines([self.parked("p1", *qs)]))
        self.assertRegex(out, r"\? p1 .*blocked: waits for tree/x  5h00  \+4 more")
        self.assertNotIn("6f1c-uuid", out)
        self.assertEqual(len([l for l in out.split("\n") if l.startswith("? ")]), 1)

    def test_gate_decision_shows_red_gate_without_last_status(self):
        t = self.parked("g1", waitq("The gate of branch voice failed after 4 automatic fixes", "voice"))
        raw = "\n".join(T.render_trees(snap([t], {}), 120, 40, None, NOW))
        self.assertIn(f"{W.RED}gate ✗", raw)

    def test_wait_age_comes_from_the_decision_not_the_node(self):
        t = tree("t1", branches=("building",))
        t["branches"][0]["name"] = "quiet"
        t["waiting_on_owner"] = True
        t["waiting"] = [waitq("node n0 of branch quiet reported blocked", "quiet", 3 * 3600, "n0")]
        nodes = leafnodes(("quiet", "running", 5 * 60), ("busy", "running", 5))
        line = [l for l in self.lines([t], {"t1": nodes}) if "quiet" in l and "waiting" in l and "?" in l][0]
        self.assertRegex(line, r"waiting +3h00")

    def test_waiting_row_is_one_line_with_oldest_reason_and_more(self):
        t = self.parked("p1", waitq("node n of branch x reported blocked; waits-for: tree/y", "x", 100),
                        waitq("Tree p1 has had only parked branches for over 24 hours", "root", 9000),
                        waitq("The gate of branch g failed after 2 automatic fixes", "g", 50))
        out = self.lines([t])
        row = [l for l in out if l.startswith("? ")]
        self.assertEqual(len(row), 1)
        self.assertRegex(row[0], r"^\? p1 +1/2 +\$1\.00 +gate ✗ +parked >24h: keep or drop\? +2h30 +\+2 more$")

    def test_reason_tally_counts_questions_by_bucket(self):
        qs = [waitq("Tree t has had only parked branches for over 24 hours")] * 3
        qs += [waitq("The gate of branch g failed after 2 automatic fixes")] * 2
        qs += [waitq("node n of branch x reported blocked")]
        qs += [waitq("merging spec/a into the branch failed")]
        qs += [waitq("Branch a cannot merge: it changed files outside its declared paths")]
        out = self.lines([self.parked("p1", *qs)])
        self.assertIn("parked >24h 3 · gate red 2 · blocked 1 · merge failed 1 · other 1", out)

    def test_running_is_drawn_first_even_with_200_waiting_trees(self):
        trees = [self.parked(f"p{i:03}", waitq("Tree t has had only parked branches", secs=1000 + i))
                 for i in range(200)] + [tree(f"run{i}", ago=i) for i in range(5)]
        nodes = {f"run{i}": NODES for i in range(5)}
        out = plain(T.render_trees(snap(trees, nodes), 200, 50, None, NOW))
        self.assertEqual(len(out), 50)
        self.assertEqual(sum(l.count("▾ run") for l in out), 5)  # two columns at 200 wide
        self.assertIn("RUNNING (5)", "\n".join(out))
        self.assertRegex(out[-1], r"^… \d+ waiting below$")
        self.assertEqual([l for l in out if l.startswith("? ")][0][:6], "? p199")  # oldest wait first

    def test_scrolling_keeps_the_selection_drawn(self):
        trees = [self.parked(f"p{i:03}", waitq("Tree t has had only parked branches", secs=10000 - i))
                 for i in range(60)] + [tree("run")]
        nodes = {"run": NODES}
        order = T.selectable_ids(snap(trees, nodes), None, NOW)
        ui = {"screen": "list", "sel": None}
        seen_above = False
        for _ in range(30):
            ui = T.handle_key(ui, "pgdn" if _ % 2 else "down", order)
            out = plain(T.render_trees(snap(trees, nodes), 120, 20, None, NOW, ui))
            self.assertTrue(any(l.startswith("› " + ui["sel"]) for l in out), (ui, out))
            self.assertIn("RUNNING (1)", "\n".join(out))
            seen_above = seen_above or any(" above" in l for l in out)
        self.assertTrue(seen_above)
        for _ in range(30):
            ui = T.handle_key(ui, "pgup" if _ % 2 else "up", order)
            out = plain(T.render_trees(snap(trees, nodes), 120, 20, None, NOW, ui))
            self.assertTrue(any(l.startswith("› " + ui["sel"]) for l in out), (ui, out))
        self.assertEqual(ui["sel"], "run")
        self.assertIn("WAITING ON YOU (60)", "\n".join(out))

    def test_enter_opens_detail_of_a_waiting_tree_and_page_keys_decode(self):
        t = self.parked("p1")
        order = T.selectable_ids(snap([t, tree("run")], {"run": NODES}), None, NOW)
        self.assertEqual(order, ["run", "p1"])
        ui = T.handle_key({"screen": "list", "sel": "run"}, "down", order)
        ui = T.handle_key(ui, "enter", order)
        self.assertEqual((ui["screen"], ui["sel"]), ("detail", "p1"))
        out = plain(T.render_trees(snap([t, tree("run")], {"run": NODES}), 120, 40, None, NOW, ui))
        self.assertIn("p1", out[0])
        self.assertTrue(any("loading…" in l for l in out))
        feed = lambda *c: iter(c).__next__  # noqa: E731
        self.assertEqual(T.decode_key("\xe0", feed("I"), sequences=False), "pgup")
        self.assertEqual(T.decode_key("\x00", feed("Q"), sequences=False), "pgdn")
        self.assertEqual(T.decode_key("\x1b", feed("[", "5", "~")), "pgup")
        self.assertEqual(T.decode_key("\x1b", feed("[", "6", "~")), "pgdn")

    def test_cost_marks_unmeasured_runs_and_hides_a_bare_zero(self):
        t = tree("t1", usd=0.0)
        t["cost"] = {"runs": 0, "usd": 0.0}
        self.assertEqual(T.fmt_cost(t), "")
        t["cost"] = {"runs": 4, "usd": 2.5, "unmeasured_runs": 1}
        self.assertEqual(T.fmt_cost(t), "$2.50+")
        t["cost"] = {"runs": 4, "usd": 2.5}
        self.assertEqual(T.fmt_cost(t), "$2.50")

    def test_progress_without_nodes_ignores_dropped_branches(self):
        t = tree("t1", branches=("merged", "dropped", "dropped", "building"))
        self.assertEqual(T.leaf_stats(t, []), (1, 2))

    def test_branch_state_settles_a_failed_node(self):
        t = tree("t1", branches=("merged", "merged", "dropped", "building"))
        nodes = leafnodes(("b0", "failed", 60), ("b1", "failed", 60), ("b2", "failed", 60),
                          ("b3", "running", 60))
        self.assertEqual([T.node_status(t, n) for n in nodes[1:]],
                         ["done", "done", "dropped", "running"])
        self.assertEqual(T.leaf_stats(t, nodes), (2, 3))
        self.assertEqual(T.tree_word(t, nodes)[0], "")
        self.assertFalse(T.tree_problem(t, nodes, [], time.time()))

    def test_a_failed_node_of_a_live_branch_still_fails(self):
        t = tree("t1", branches=("building",))
        nodes = leafnodes(("b0", "failed", 60))
        self.assertEqual(T.tree_word(t, nodes)[0], "failed")


def parked_tree(tid, secs):
    t = tree(tid, branches=("parked", "merged"), ago=40 * 3600)
    t["waiting"] = [waitq("Tree x had only parked branches", secs=secs)]
    t["waiting_on_owner"] = True
    return t


class TwoColumnTests(unittest.TestCase):
    """The running trees side by side once each column gets `COLUMN_MIN_COLS`."""

    @staticmethod
    def fixture(extra=()):
        sizes = {"r0": 3, "r1": 1, "r2": 1, "r3": 2}  # leaves per tree -> blocks of 4, 2, 2, 3 lines
        trees = [tree(tid, ago=i) for i, tid in enumerate(sizes)]
        nodes = {tid: leafnodes(*[(f"{tid}-leaf{j}", "running", 5) for j in range(n)])
                 for tid, n in sizes.items()}
        return list(trees) + list(extra), nodes

    def out(self, trees, nodes, cols=200, rows=60, ui=None):
        return plain(T.render_trees(snap(trees, nodes), cols, rows, None, NOW, ui))

    def test_wide_terminal_splits_running_trees_in_two_columns(self):
        trees, nodes = self.fixture()
        out = self.out(trees, nodes)
        col_w = (200 - T.GUTTER_WIDTH) // 2
        self.assertTrue(any(l.startswith("RUNNING (4)") for l in out))
        head = [l for l in out if "▾ r0" in l][0]
        self.assertEqual(head.index("│"), col_w + 1)
        self.assertEqual(head.index("▾ r2"), col_w + T.GUTTER_WIDTH)  # the right column starts after the gutter
        self.assertTrue(all(len(l) <= 200 for l in out))
        self.assertEqual(len([l for l in out if "▾ r" in l]), 3)  # r0|r2, r3 (right only), r1 (left only)

    def test_a_tree_block_is_never_split_across_columns(self):
        trees, nodes = self.fixture()
        out = self.out(trees, nodes)
        side = {}
        for tid, n in (("r0", 3), ("r1", 1), ("r2", 1), ("r3", 2)):
            names = [f"▾ {tid}"] + [f"{tid}-leaf{j}" for j in range(n)]
            cols = set()
            for name in names:
                line = [l for l in out if name in l]
                self.assertEqual(len(line), 1, name)
                cols.add(int(line[0].index(name) > line[0].index("│")))
            self.assertEqual(len(cols), 1, tid)
            side[tid] = cols.pop()
        self.assertEqual(side, {"r0": 0, "r1": 0, "r2": 1, "r3": 1})  # balanced 6 / 5, in reading order

    def test_questions_are_truncated_to_the_half_width(self):
        t = ask(tree("r0", ago=0), "word " * 80)
        trees, nodes = self.fixture()
        trees[0] = t
        out = self.out(trees, nodes)
        q = [l for l in out if "b0: word" in l][0]
        left = q[:q.index("│")]
        self.assertIn("…", left)
        self.assertLessEqual(len(left.rstrip()), (200 - T.GUTTER_WIDTH) // 2)

    def test_narrow_terminal_keeps_one_column(self):
        trees, nodes = self.fixture()
        for cols in (120, 150, 2 * T.COLUMN_MIN_COLS + T.GUTTER_WIDTH - 1):
            out = self.out(trees, nodes, cols=cols)
            self.assertEqual(len([l for l in out if l.startswith("▾ r")]), 4, cols)
        out = self.out(trees, nodes, cols=2 * T.COLUMN_MIN_COLS + T.GUTTER_WIDTH)
        self.assertEqual(len([l for l in out if l.startswith("▾ r")]), 2)  # exactly wide enough

    def test_a_single_running_tree_is_not_split(self):
        out = self.out([tree("t1")], {"t1": NODES})
        self.assertEqual(len([l for l in out if l.startswith("▾ t1")]), 1)

    def test_selection_stays_visible_while_the_list_scrolls(self):
        waiting = []
        for i in range(40):
            p = tree(f"p{i:02}", branches=("parked", "merged"), ago=40 * 3600)
            p["waiting"] = [waitq("Tree x has had only parked branches", secs=9000 - i)]
            p["waiting_on_owner"] = True
            waiting.append(p)
        trees, nodes = self.fixture(waiting)
        order = T.selectable_ids(snap(trees, nodes), None, NOW)
        ui = {"screen": "list", "sel": None}
        for _ in range(len(order)):
            ui = T.handle_key(ui, "down", order)
            out = self.out(trees, nodes, rows=24, ui=ui)
            self.assertTrue(any(f"› {ui['sel']}" in l for l in out), (ui["sel"], out))
            self.assertIn("RUNNING (4)", "\n".join(out))
        self.assertTrue(ui["sel"].startswith("p"))


class KeyInputTests(unittest.TestCase):
    """Windows console and VT key forms, a lone ESC, queued keys and selection across a reorder."""

    @staticmethod
    def feed(*chars):
        it = iter(chars)
        return lambda: next(it, None)

    def test_windows_prefix_arrows_and_page_keys(self):
        for pre in ("\x00", "\xe0"):
            for ch, name in (("H", "up"), ("P", "down"), ("I", "pgup"), ("Q", "pgdn")):
                self.assertEqual(T.decode_key(pre, self.feed(ch)), name)
        self.assertIsNone(T.decode_key("\xe0", self.feed("K")))  # left arrow: ignored

    def test_vt_sequences_as_sent_under_conpty(self):
        d = lambda *c: T.decode_key("\x1b", self.feed(*c))  # noqa: E731
        self.assertEqual(d("[", "A"), "up")
        self.assertEqual(d("[", "B"), "down")
        self.assertEqual(d("O", "A"), "up")
        self.assertEqual(d("O", "B"), "down")
        self.assertEqual(d("[", "5", "~"), "pgup")
        self.assertEqual(d("[", "6", "~"), "pgdn")
        self.assertEqual(d("[", "1", ";", "5", "A"), "up")  # with a modifier
        self.assertIsNone(d("[", "C"))  # right arrow: ignored, and no stray letter

    def test_lone_escape_is_back(self):
        self.assertEqual(T.decode_key("\x1b", self.feed()), "esc")
        self.assertEqual(T.decode_key("\x1b", self.feed("x")), "esc")

    def test_keys_read_all_keeps_a_burst_in_order(self):
        keys = T.Keys()
        keys.tty = True
        chars = iter(["\xe0", "P", "\x1b", "[", "B", "j", "\x1b"])
        keys._getch = lambda timeout=0.0, after_prefix=False: next(chars, None)
        self.assertEqual(keys.read_all(), ["down", "down", "j", "esc"])

    def test_keylog_records_raw_chars_and_decoded_keys(self):
        import os
        import tempfile
        fd, path = tempfile.mkstemp()
        os.close(fd)
        try:
            with mock.patch.dict(os.environ, {"HEAVY_WATCH_KEYLOG": path}):
                keys = T.Keys()
            keys.log("raw 'x'")
            keys.log("key 'x'")
            text = open(path, encoding="utf-8").read()
            self.assertIn("raw 'x'", text)
            self.assertIn("key 'x'", text)
        finally:
            os.unlink(path)

    def test_queued_keys_are_all_applied_before_one_redraw(self):
        ui = {"screen": "list", "sel": "a"}
        screen, ui, quit_ = W.apply_keys(["down", "down", "up", "down"], "trees", ui, ["a", "b", "c", "d"])
        self.assertEqual((screen, ui["sel"], quit_), ("trees", "c", False))
        screen, ui, quit_ = W.apply_keys(["enter", "esc", "b"], "trees", ui, ["a", "b", "c", "d"])
        self.assertEqual((screen, ui["screen"], quit_), ("broker", "list", False))
        self.assertTrue(W.apply_keys(["down", "q", "down"], "trees", ui, ["a"])[2])

    def test_keys_work_with_no_selection_yet(self):
        ui = {"screen": "list", "sel": None}
        _, ui, _ = W.apply_keys(["down"], "trees", ui, ["a", "b"])
        self.assertIsNotNone(ui["sel"])
        _, ui, _ = W.apply_keys(["enter"], "trees", {"screen": "list", "sel": None}, ["a", "b"])
        self.assertEqual(ui["screen"], "detail")

    def test_selection_stays_and_is_in_view_when_the_snapshot_reorders(self):
        trees = [parked_tree(f"p{i:03}", 10000 - i) for i in range(60)]
        order = T.selectable_ids(snap(trees), None, NOW)
        ui = {"screen": "list", "sel": order[40]}
        _, ui, _ = W.apply_keys([], "trees", ui, order)
        # a new, older wait appears at the head: every row shifts, the id stays selected
        trees2 = [parked_tree("p999", 99999)] + trees
        order2 = T.selectable_ids(snap(trees2), None, NOW)
        self.assertNotEqual(order.index(ui["sel"]), order2.index(ui["sel"]))
        _, ui, _ = W.apply_keys([], "trees", ui, order2)
        self.assertEqual(ui["sel"], order[40])
        out = plain(T.render_trees(snap(trees2), 120, 20, None, NOW, ui))
        self.assertTrue(any(l.startswith("› " + ui["sel"]) for l in out), out)

    def test_key_hint_shows_when_there_is_room_and_drops_when_tight(self):
        roomy = plain(T.render_trees(snap([tree("t1")], {"t1": NODES}), 120, 30, None, NOW))
        self.assertEqual(roomy[-1], T.KEY_HINT)
        tight = plain(T.render_trees(snap([tree("t1")], {"t1": NODES}), 120, 8, None, NOW))
        self.assertNotIn(T.KEY_HINT, tight)
        self.assertLessEqual(len(tight), 8)


if __name__ == "__main__":
    unittest.main()
