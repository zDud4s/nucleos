#!/usr/bin/env python3
"""Tests for the navigable broker screen (`scripts/broker_view.py`) and the decision actions of the
trees detail screen (`scripts/tree_view.py`): selection and detail over a hand-written broker state,
the answer flow (option pick, y, n, free text, daemon error) with a stubbed HTTP client, and the
text mode that must not leak q/t/b. No network, no TTY, no live host state."""

from __future__ import annotations

import importlib.util
import io
import json
import os
import re
import shutil
import sys
import tempfile
import time
import unittest
import urllib.error
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts"))


def _load(name: str, path: Path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


W = _load("heavy_watch_for_broker_tests", ROOT / "scripts" / "heavy_watch.py")
T = W.tree_view
B = W.broker_view
T.HW = W
heavy = W.heavy
ANSI = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")


def plain(lines) -> list[str]:
    return [ANSI.sub("", l) for l in lines]


class BrokerViewTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="heavy-bv-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        self.dir = self.tmp / "state"
        for sub in ("wt", "queue", "held", "progress", "failfirst"):
            (self.dir / sub).mkdir(parents=True)
        env = mock.patch.dict(os.environ, {"NUCLEOS_HEAVY_DIR": str(self.dir), "NUCLEOS_HEAVY_CAPACITY": "4",
                                           "NUCLEOS_HEAVY_TARGET_SLOTS": "3"})
        env.start()
        self.addCleanup(env.stop)
        # No live host state: no psutil (RAM, rustc children) and no stray rustc scan.
        for patch in (mock.patch.object(W, "psutil", None), mock.patch.object(W, "stray_rustc", return_value=[]),
                      mock.patch.object(W, "session_title", return_value=None)):
            patch.start()
            self.addCleanup(patch.stop)
        W._history_cache.update({"size": -1, "rows": []})  # the log is cached by size, across states
        _, ctime = heavy.proc_identity(os.getpid())
        self.rec = {"pid": os.getpid(), "ctime": ctime, "weight": 1, "prio": 1, "agent": "agent-7",
                    "worktree": str(self.tmp), "argv": ["cargo", "test", "-p", "demo"]}

    def write(self, sub: str, name: str, rec: dict, age: float = 0.0) -> Path:
        p = self.dir / sub / name
        p.write_text(json.dumps(rec), encoding="utf-8")
        if age:
            t = time.time() - age
            os.utime(p, (t, t))
        return p

    def model(self) -> dict:
        keep: dict = {}
        W.render({}, 120, 40, keep)
        b = keep["build"]
        return {k: b[k] for k in ("header", "alerts", "items")}

    def seed(self) -> None:
        self.write("held", "h1", {**self.rec, "acquired": time.time() - 90})
        self.write("queue", f"1-{time.time_ns()}-{os.getpid()}", {**self.rec, "argv": ["cargo", "clippy"]}, age=20)
        row = {"ts": "2026-12-01T10:00:00+0000", "end": "2026-12-01T10:03:00+0000", "exit": 101, "run_s": 180.0,
               "worktree": str(self.tmp), "argv": heavy._log_argv(["cargo", "test", "-p", "demo"]),
               "tests_failed": 2, "wait_token_s": 4.5}
        (self.dir / "log.jsonl").write_text(json.dumps(row) + "\n", encoding="utf-8")
        (self.dir / "failfirst" / "a.json").write_text(json.dumps({
            "worktree": str(self.tmp), "argv": ["cargo", "test", "-p", "demo"], "ids": ["m::t_one", "m::t_two"]}),
            encoding="utf-8")
        (self.dir / "denials.jsonl").write_text(
            json.dumps({"ts": time.time(), "adm": {"why": ["ram"]}}) + "\n", encoding="utf-8")

    def test_items_cover_running_queued_recent_and_denials(self) -> None:
        self.seed()
        ids = B.item_ids(self.model())
        kinds = [i.split(":")[0] for i in ids]
        self.assertEqual(kinds[0], "run")
        for want in ("queue", "log", "denial"):
            self.assertIn(want, kinds)

    def test_selection_moves_over_every_section_and_enter_esc(self) -> None:
        self.seed()
        order = B.item_ids(self.model())
        ui = {"screen": "list", "sel": None}
        for _ in range(len(order) + 3):
            ui = B.handle_key(ui, "down", order)
        self.assertEqual(ui["sel"], order[-1])
        ui = B.handle_key(ui, "up", order)
        self.assertEqual(ui["sel"], order[-2])
        ui = B.handle_key(ui, "enter", order)
        self.assertEqual(ui["screen"], "detail")
        ui = B.handle_key(ui, "esc", order)
        self.assertEqual((ui["screen"], ui["sel"]), ("list", order[-2]))
        self.assertTrue(B.handle_key(ui, "o", order)["raw"])

    def test_list_marks_the_selection_and_ends_with_a_hint(self) -> None:
        self.seed()
        m = self.model()
        ui = {"screen": "list", "sel": B.item_ids(m)[1]}
        out = plain(B.render_broker(m, [], 120, 30, ui))
        self.assertEqual(out[-1], B.KEY_HINT)
        self.assertEqual(sum(l.startswith("› ") for l in out), 1)

    def test_selected_row_stays_in_view_in_a_tall_list(self) -> None:
        items = [{"id": f"q{i}", "section": "QUEUED", "row": f"row {i}", "detail": []} for i in range(60)]
        m = {"header": "h", "alerts": [], "items": items}
        ui = {"screen": "list", "sel": "q40"}
        out = plain(B.render_broker(m, [], 100, 15, ui))
        self.assertLessEqual(len(out), 15)
        self.assertTrue(any(l.startswith("› row 40") for l in out), out)

    def test_running_detail_has_argv_worktree_pid_agent_and_failing_tests(self) -> None:
        self.seed()
        m = self.model()
        ui = {"screen": "detail", "sel": B.item_ids(m)[0]}
        text = "\n".join(plain(B.render_broker(m, [], 160, 60, ui)))
        for want in ("cargo test -p demo", str(self.tmp), str(os.getpid()), "agent-7", "m::t_one",
                     "elapsed", "EARLIER RUNS", "exit 101", "progress"):
            self.assertIn(want, text)

    def test_queued_and_finished_details(self) -> None:
        self.seed()
        m = self.model()
        by = {i["id"].split(":")[0]: i["id"] for i in m["items"]}
        q = "\n".join(plain(B.render_broker(m, [], 160, 60, {"screen": "detail", "sel": by["queue"]})))
        self.assertIn("cargo clippy", q)
        self.assertIn("waiting", q)
        fin = "\n".join(plain(B.render_broker(m, [], 160, 60, {"screen": "detail", "sel": by["log"]})))
        for want in ("exit code", "101", "log.jsonl", "m::t_two", "queue wait", "wait token 4.5s"):
            self.assertIn(want, fin)

    def test_detail_of_a_vanished_item_says_so_and_scrolls(self) -> None:
        out = plain(B.render_broker({"items": []}, [], 80, 10, {"screen": "detail", "sel": "gone"}))
        self.assertIn("gone", " ".join(out))
        m = {"items": [{"id": "x", "section": "S", "row": "r", "detail": [f"line {i}" for i in range(50)]}]}
        ui = {"screen": "detail", "sel": "x"}
        ui = B.handle_key(ui, "pgdn", ["x"])
        out = plain(B.render_broker(m, [], 80, 12, ui))
        self.assertEqual(len(out), 12)
        self.assertNotIn("line 0", " ".join(out))

    def test_broker_keys_through_apply_keys_and_no_write_to_state(self) -> None:
        self.seed()
        before = sorted(p.name for p in self.dir.rglob("*"))
        order = B.item_ids(self.model())
        screen, ui, quit_ = W.apply_keys(["down", "enter"], "broker", {"screen": "list", "sel": None}, order)
        self.assertEqual((screen, ui["screen"], quit_), ("broker", "detail", False))
        screen, ui, _ = W.apply_keys(["esc", "t"], screen, ui, order)
        self.assertEqual(screen, "trees")
        self.assertEqual(before, sorted(p.name for p in self.dir.rglob("*")))


def waitq(did="d1", question="Merge or park?", branch="api", secs=120):
    return {"decision_id": did, "question": question, "branch": branch, "wait_secs": secs}


def tree_with(*questions):
    return {"id": "t1", "title": "Tree one", "state": "open", "branches": [{"name": "api", "state": "parked"}],
            "waiting": list(questions), "waiting_on_owner": True}


CHOICES = "Which way?\n1) merge it\n2) park it\n3) drop it"


class FakeClient:
    def __init__(self, reply=None, error=None):
        self.reply, self.error, self.calls = reply or {"id": "d1", "relaunched": None}, error, []

    def post(self, path, body, timeout=30.0):
        self.calls.append((path, body))
        if self.error:
            raise self.error
        return self.reply


def http_error(code, message):
    return urllib.error.HTTPError("http://x", code, "err", {}, io.BytesIO(json.dumps({"error": message}).encode()))


class AnswerFlowTests(unittest.TestCase):
    def run_keys(self, keys, tree, client=None, ui=None):
        client = client or FakeClient()
        ui = ui or {"screen": "detail", "sel": "t1"}
        screen, ui, quit_ = W.apply_keys(keys, "trees", ui, ["t1"], tree=tree,
                                         run=lambda act: T.perform(client, act))
        return ui, client, quit_

    def test_options_are_parsed_from_the_question(self) -> None:
        self.assertEqual(T.parse_options(CHOICES), ["1) merge it", "2) park it", "3) drop it"])
        self.assertEqual(T.parse_options("Pick:\n(a) one\n(b) two"), ["a) one", "b) two"])
        self.assertEqual(T.parse_options("Only one\n1) alone"), [])
        self.assertEqual(T.parse_options("plain question"), [])

    def test_pick_by_number_asks_for_confirmation_with_the_exact_line(self) -> None:
        tree = tree_with(waitq(question=CHOICES))
        ui, client, _ = self.run_keys(["a", "2"], tree)
        self.assertEqual(ui["mode"], "confirm")
        self.assertEqual(client.calls, [])  # nothing is sent before y
        snap = {"overview": [tree], "nodes": {}, "error": None}
        out = plain(T.render_detail(snap, "t1", 100, 30, [], time.time(), ui))
        self.assertIn('answer "2) park it" to Which way? 1) merge it 2) park it 3) drop it? y/n', out[-1])

    def test_pick_with_arrows_and_enter_then_y_sends_the_answer(self) -> None:
        tree = tree_with(waitq(question=CHOICES))
        ui, client, _ = self.run_keys(["a", "down", "down", "enter", "y"], tree)
        self.assertEqual(client.calls, [("/tree-decisions/d1/answer", {"answer": "3) drop it"})])
        self.assertIn("answered", ui["notice"])
        self.assertEqual(ui["done"], ["d1"])
        self.assertNotIn("mode", ui)

    def test_confirm_n_or_esc_sends_nothing(self) -> None:
        tree = tree_with(waitq(question=CHOICES))
        for no in ("n", "esc"):
            ui, client, _ = self.run_keys(["a", "1", no], tree)
            self.assertEqual(client.calls, [])
            self.assertNotIn("mode", ui)
            self.assertIn("cancelled", ui["notice"])
            self.assertNotIn("done", ui)

    def test_free_text_answer_when_there_are_no_options(self) -> None:
        tree = tree_with(waitq(question="What should the branch be called?"))
        ui, client, _ = self.run_keys(["a", "N", "e", "w", " ", "x", "backspace", "1", "enter"], tree)
        self.assertEqual(ui["mode"], "confirm")
        self.assertEqual(ui["confirm"]["answer"], "New 1")
        ui, client, _ = self.run_keys(["y"], tree, client, ui)
        self.assertEqual(client.calls[0][1], {"answer": "New 1"})

    def test_free_text_can_be_chosen_among_options(self) -> None:
        tree = tree_with(waitq(question=CHOICES))
        ui, client, _ = self.run_keys(["a", "down", "down", "down", "enter", "o", "k", "enter", "y"], tree)
        self.assertEqual(client.calls[0][1], {"answer": "ok"})

    def test_empty_text_is_not_submitted_and_esc_cancels_text(self) -> None:
        tree = tree_with(waitq(question="Name?"))
        ui, client, _ = self.run_keys(["a", "enter"], tree)
        self.assertEqual(ui["mode"], "text")
        ui, client, _ = self.run_keys(["esc"], tree, client, ui)
        self.assertNotIn("mode", ui)
        self.assertEqual(ui["screen"], "detail")  # Esc leaves the typing, not the screen
        self.assertEqual(client.calls, [])

    def test_daemon_error_is_shown_and_the_decision_stays_open(self) -> None:
        tree = tree_with(waitq(question=CHOICES))
        client = FakeClient(error=http_error(409, "decision d1 is already answered"))
        ui, client, _ = self.run_keys(["a", "1", "y"], tree, client)
        self.assertIn("daemon refused (409): decision d1 is already answered", ui["notice"])
        self.assertNotIn("done", ui)
        snap = {"overview": [tree], "nodes": {}, "error": None}
        out = plain(T.render_detail(snap, "t1", 100, 30, [], time.time(), ui))
        self.assertTrue(any("already answered" in l for l in out))
        down = FakeClient(error=OSError("refused"))
        ui, _, _ = self.run_keys(["a", "1", "y"], tree, down)
        self.assertIn("daemon not reachable", ui["notice"])

    def test_drop_goes_through_a_confirmation_and_sends_drop_true(self) -> None:
        tree = tree_with(waitq(question="Park or go?"))
        ui, client, _ = self.run_keys(["d"], tree)
        self.assertEqual(ui["mode"], "confirm")
        self.assertEqual(client.calls, [])
        ui, client, _ = self.run_keys(["y"], tree, client, ui)
        self.assertEqual(client.calls, [("/tree-decisions/d1/answer", {"answer": "", "drop": True})])

    def test_arrows_choose_between_questions(self) -> None:
        tree = tree_with(waitq("d1", "First?", "a"), waitq("d2", "Second?", "b"))
        ui, client, _ = self.run_keys(["down", "a", "x", "enter", "y"], tree)
        self.assertEqual(client.calls[0][0], "/tree-decisions/d2/answer")

    def test_text_mode_does_not_leak_q_t_b(self) -> None:
        tree = tree_with(waitq(question="Name?"))
        ui, _, quit_ = self.run_keys(["a", "q", "t", "b", "Q"], tree)
        self.assertFalse(quit_)
        self.assertEqual(ui["text"], "qtbQ")
        screen, ui2, quit_ = W.apply_keys(["q"], "trees", ui, ["t1"], tree=tree)
        self.assertEqual((screen, quit_), ("trees", False))
        self.assertEqual(ui2["text"], "qtbQq")

    def test_outside_text_mode_q_t_b_still_work(self) -> None:
        tree = tree_with(waitq(question=CHOICES))
        self.assertTrue(self.run_keys(["a", "q"], tree)[2])  # pick mode is not typing
        screen, ui, _ = W.apply_keys(["b"], "trees", {"screen": "detail", "sel": "t1"}, ["t1"], tree=tree)
        self.assertEqual(screen, "broker")

    def test_key_hint_lists_the_actions_and_text_prompt_shows_typing(self) -> None:
        tree = tree_with(waitq(question="Name?"))
        snap = {"overview": [tree], "nodes": {}, "error": None}
        out = plain(T.render_detail(snap, "t1", 100, 30, [], time.time(), {"screen": "detail", "sel": "t1"}))
        self.assertRegex(out[-1], r"a answer · d drop")
        ui, _, _ = self.run_keys(["a", "h", "i"], tree)
        out = plain(T.render_detail(snap, "t1", 100, 30, [], time.time(), ui))
        self.assertIn("answer: hi", out[-2])

    def test_decode_key_keeps_case_only_when_typing(self) -> None:
        self.assertEqual(T.decode_key("A", lambda: None), "a")
        self.assertEqual(T.decode_key("A", lambda: None, keep_case=True), "A")

    def test_perform_reports_relaunch_and_url_quotes_the_id(self) -> None:
        client = FakeClient(reply={"id": "x", "relaunched": "run-9"})
        ok, msg = T.perform(client, {"id": "a/b", "answer": "go"})
        self.assertTrue(ok)
        self.assertIn("relaunched run-9", msg)
        self.assertEqual(client.calls[0][0], "/tree-decisions/a%2Fb/answer")


if __name__ == "__main__":
    unittest.main()
