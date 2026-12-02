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
    return time.strftime("%Y-%m-%dT%H:%M:%S", t) + ".123456789+00:00"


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
    def render(self, s, jobs=None, cols=200, rows=40):
        return plain(T.render_trees(s, cols, rows, jobs, NOW))

    def test_nesting_connectors_and_icons(self):
        out = self.render(snap([tree("t1", waiting=2, usd=4.1)], {"t1": NODES}))
        text = "\n".join(out)
        self.assertIn("[b] broker   [t] trees", out[0])
        self.assertIn("TREES (1)", text)
        self.assertRegex(text, r"▾ t1 +running +\$4\.10 +2 waiting on you")
        self.assertRegex(text, r"├ ● topicos-api +leaf +running")
        self.assertRegex(text, r"├ ✓ topicos-ui +leaf +done")
        self.assertRegex(text, r"└ ○ topicos-docs +leaf +planned")

    def test_ctx_percent_only_with_budget_and_peak(self):
        out = "\n".join(self.render(snap([tree("t1")], {"t1": NODES})))
        self.assertIn("ctx 61%", out)
        self.assertNotIn("ctx 61%", [l for l in out.split("\n") if "topicos-ui" in l][0])

    def test_children_of_an_orchestrator_nest_below_it(self):
        nodes = [node("r", None, "root", "root", "running"),
                 node("o", "r", "orch", "orchestrator", "running"),
                 node("l1", "o", "leaf1", "leaf", "done"),
                 node("l2", "o", "leaf2", "leaf", "failed")]
        out = self.render(snap([tree("t1")], {"t1": nodes}))
        text = "\n".join(out)
        self.assertRegex(text, r"└ ● orch +orchestrator +running")
        self.assertRegex(text, r"\s{2}├ ✓ leaf1")
        self.assertRegex(text, r"\s{2}└ ✗ leaf2")

    def test_colours_follow_status(self):
        raw = "\n".join(T.render_trees(snap([tree("t1")], {"t1": NODES}), 200, 40, None, NOW))
        self.assertIn(f"{W.CYAN}●", raw)
        self.assertIn(f"{W.GREEN}✓", raw)
        self.assertIn(f"{W.DIM}○", raw)
        self.assertIn(f"{W.YELLOW}", T.icon("blocked"))
        self.assertIn(f"{W.RED}", T.icon("failed"))

    def test_waiting_tag_is_yellow_and_absent_when_not_waiting(self):
        raw = "\n".join(T.render_trees(snap([tree("t1", waiting=1)], {"t1": NODES}), 200, 40, None, NOW))
        self.assertIn(f"{W.YELLOW}1 waiting on you", raw)
        out = "\n".join(self.render(snap([tree("t1")], {"t1": NODES})))
        self.assertNotIn("waiting on you", out)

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
        self.assertIn("TREES (1)", text)
        self.assertLess(text.index("▾ live"), text.index("▸ fin"))
        self.assertRegex(text, r"▸ fin +finished +\$2\.50")
        self.assertNotIn("old", text.replace("topicos", ""))
        self.assertNotIn("stale", text)

    def test_timeline_keeps_a_finished_tree_recent(self):
        t = tree("tl", state="finished", branches=("merged",), ago=9 * 3600,
                 timeline=[{"at": iso(600)}])
        self.assertIn("▸ tl", "\n".join(self.render(snap([t]))))

    def test_long_output_is_cut_to_rows_and_clipped_to_cols(self):
        many = [tree(f"t{i}") for i in range(30)]
        out = self.render(snap(many), cols=30, rows=10)
        self.assertEqual(len(out), 10)
        self.assertIn("more lines", out[-1])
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

    def test_poller_reports_unreachable_and_keeps_old_data(self):
        client = mock.Mock(url="http://127.0.0.1:1")
        client.reachable.return_value = False
        p = T.Poller(client)
        p._set(overview=[tree("t1")])
        p.poll_overview()
        s = p.snapshot()
        self.assertEqual(s["error"], "daemon not reachable at http://127.0.0.1:1")
        self.assertEqual(len(s["overview"]), 1)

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


if __name__ == "__main__":
    unittest.main()
