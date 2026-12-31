"""The global PreToolUse guards: checkout resolution from the files, the prefilter that runs
before it, and the trace of an invocation that did not finish."""

import contextlib
import importlib.util
import io
import json
import os
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path
from unittest import mock

SCRIPTS = Path(__file__).resolve().parent.parent


def load(name, path):
    spec = importlib.util.spec_from_file_location(name, path)
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def git(*args, cwd):
    return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@t",
                           "-c", "protocol.file.allow=always", *args],
                          cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


class Sandbox(unittest.TestCase):
    """A temp directory and an environment free of the GIT_* a git hook would leave."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory(ignore_cleanup_errors=True)
        self.addCleanup(tmp.cleanup)
        self.tmp = Path(tmp.name).resolve()
        clean = {k: v for k, v in os.environ.items()
                 if not k.startswith("GIT_") and k != "NUCLEOS_HEAVY_MAIN"}
        clean["GIT_CEILING_DIRECTORIES"] = str(self.tmp)
        clean["NUCLEOS_HEAVY_DIR"] = str(self.tmp / "heavy")
        env = mock.patch.dict(os.environ, clean, clear=True)
        env.start()
        self.addCleanup(env.stop)


class ResolveMainTests(Sandbox):
    def setUp(self):
        super().setUp()
        self.hc = load("heavy_classify_under_test", SCRIPTS / "heavy_classify.py")
        self.worktrees = load("no_sibling_worktree",
                              SCRIPTS / "global_hooks" / "no-sibling-worktree.py")
        self.main = self.tmp / "main"
        self.lib = self.tmp / "lib"
        for repo in (self.main, self.lib):
            repo.mkdir()
            git("init", "-q", cwd=repo)
            git("commit", "--allow-empty", "-q", "-m", "x", cwd=repo)
        git("submodule", "add", "-q", str(self.lib), "sub", cwd=self.main)
        self.linked = self.tmp / "linked"
        git("worktree", "add", "-q", str(self.linked), "-b", "side", cwd=self.main)
        (self.main / "a" / "b").mkdir(parents=True)
        (self.linked / "c").mkdir()
        self.outside = self.tmp / "outside"
        self.outside.mkdir()

    def places(self):
        return [self.main, self.main / "a" / "b", self.main / ".git", self.linked,
                self.linked / "c", self.main / "sub"]

    def test_answers_what_git_answers(self):
        for place in self.places():
            want = Path(git("rev-parse", "--path-format=absolute", "--git-common-dir",
                            cwd=place)).resolve().parent
            with self.subTest(place=place):
                self.assertEqual(Path(self.hc.resolve_main(place, {})).resolve(), want)

    def test_main_checkout_of_worktrees_and_subdirectories(self):
        for place in (self.main, self.main / "a" / "b", self.linked, self.linked / "c"):
            with self.subTest(place=place):
                self.assertEqual(Path(self.hc.resolve_main(place, {})), self.main)
                self.assertEqual(self.worktrees.main_root(str(place)),
                                 os.path.normcase(str(self.main)))

    def test_outside_a_repository_and_override(self):
        self.assertIsNone(self.hc.resolve_main(self.outside, {}))
        self.assertIsNone(self.hc.resolve_main(self.tmp / "absent", {}))
        self.assertIsNone(self.worktrees.main_root(str(self.outside)))
        got = self.hc.resolve_main(self.outside, {"NUCLEOS_HEAVY_MAIN": str(self.lib)})
        self.assertEqual(Path(got), self.lib)

    def test_a_submodule_has_no_main_root(self):
        self.assertIsNone(self.worktrees.main_root(str(self.main / "sub")))

    def test_worktree_outside_the_repository_is_denied(self):
        def answer(command):
            event = {"cwd": str(self.main), "tool_input": {"command": command}}
            out = io.StringIO()
            with mock.patch("sys.stdin", io.StringIO(json.dumps(event))), \
                    contextlib.redirect_stdout(out), contextlib.suppress(SystemExit):
                self.worktrees.main()
            return out.getvalue()

        self.assertIn("deny", answer("git worktree add ../beside -b x"))
        self.assertIn("deny", answer("cd a && git worktree add ../../beside"))
        self.assertEqual(answer("git worktree add .claude/worktrees/x -b x"), "")
        self.assertEqual(answer("git status"), "")


class PrefilterTests(unittest.TestCase):
    def setUp(self):
        self.guard = load("heavy_guard_under_test", SCRIPTS / "heavy_guard.py")

    def can(self, command, tool="Bash", **extra):
        return self.guard.can_match({"tool_name": tool, "tool_input": {"command": command},
                                     **extra})

    def test_every_command_a_rule_could_catch_passes(self):
        for command in ("cargo test", "FOO=1 cargo build", "cd core && cargo clippy",
                        "echo x; cargo check", "npm run build", "npx tsc", "tsc -b",
                        "go test ./...", "bash scripts/gates.sh", "sh -c 'cargo build'",
                        "python scripts/heavy.py cargo test", "./scripts/gates.sh",
                        "C:/cargo/bin/cargo.exe build", "cmd /c cargo build",
                        "xargs cargo fmt", "find . -exec cargo fmt ;", "make all", "just test",
                        "eval 'cargo build'"):
            with self.subTest(command=command):
                self.assertTrue(self.can(command))
        self.assertTrue(self.can("iex 'cargo build'", tool="PowerShell"))
        self.assertTrue(self.can("cargo test", agent_id="a1"))

    def test_classifiable_commands_are_never_filtered_out(self):
        hc = self.guard._load_classify()
        for argv in (["cargo", "test"], ["npm", "run", "build"], ["go", "build"],
                     ["bash", "scripts/gates.sh"], ["python", "scripts/gates.py"],
                     ["scripts/gates.sh"], ["make"], ["ls"], ["git", "status"]):
            with self.subTest(argv=argv):
                if hc.classify(argv) != hc.Verdict():
                    self.assertTrue(hc.could_match(argv))

    def test_other_commands_reach_no_checkout_resolution(self):
        for command in ("git status", "ls -la", "echo hi", "cd core && git diff", ""):
            with self.subTest(command=command):
                self.assertFalse(self.can(command))

    def test_only_worktree_isolation_matters_for_an_agent(self):
        def agent(tool_input):
            return self.guard.can_match({"tool_name": "Agent", "tool_input": tool_input})

        self.assertTrue(agent({"isolation": "worktree"}))
        self.assertFalse(agent({"prompt": "cargo test"}))


class TraceTests(Sandbox):
    def setUp(self):
        super().setUp()
        self.trace = load("guard_trace_under_test", SCRIPTS / "guard_trace.py")
        self.log = self.tmp / "heavy" / "guard.jsonl"
        self.markers = self.log.parent / self.trace.MARKER_DIR
        self.markers.mkdir(parents=True)

    def plant(self, pid, age, name="m.json"):
        marker = self.markers / name
        marker.write_text(json.dumps({
            "guard": "heavy_guard", "tool": "Bash", "command": "cargo test", "session": "s",
            "stage": "resolve_main", "pid": pid, "started": time.time() - age, "timeout": 15,
        }), encoding="utf-8")
        return marker

    def lines(self):
        if not self.log.is_file():
            return []
        return [json.loads(line) for line in self.log.read_text(encoding="utf-8").splitlines()]

    def sweep(self):
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            self.trace.sweep(self.log, 15)
        return err.getvalue()

    def assert_reported(self, marker, said):
        (line,) = self.lines()
        self.assertEqual((line["event"], line["guard"], line["tool"], line["command"],
                          line["stage"]),
                         ("unfinished", "heavy_guard", "Bash", "cargo test", "resolve_main"))
        self.assertIn("did not finish", said)
        self.assertFalse(marker.exists())
        self.assertEqual(list(self.markers.iterdir()), [])

    def test_marker_of_a_dead_process(self):
        child = subprocess.Popen([sys.executable, "-c", "pass"])
        child.wait()
        marker = self.plant(child.pid, age=1)
        self.assert_reported(marker, self.sweep())

    def test_marker_older_than_the_hook_limit(self):
        marker = self.plant(os.getpid(), age=60)
        self.assert_reported(marker, self.sweep())

    def test_a_running_invocation_is_left_alone(self):
        marker = self.plant(os.getpid(), age=1)
        self.assertEqual(self.sweep(), "")
        self.assertTrue(marker.exists())
        self.assertEqual(self.lines(), [])

    def test_a_finished_invocation_leaves_nothing(self):
        payload = {"tool_name": "Bash", "tool_input": {"command": "x" * 900}}
        trace = self.trace.begin("g", payload, 7, 15, self.log)
        self.assertEqual(len(json.loads(trace.marker.read_text(encoding="utf-8"))["command"]), 500)
        trace.finish()
        self.assertFalse(trace.marker.exists())
        self.assertEqual(self.lines(), [])

    def test_over_budget_is_recorded(self):
        trace = self.trace.begin("g", {"tool_name": "Bash"}, -1, 15, self.log)
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            trace.finish()
        self.assertEqual([line["event"] for line in self.lines()], ["over_budget"])
        self.assertIn("over its", err.getvalue())

    def test_an_unwritable_log_changes_nothing(self):
        blocker = self.tmp / "file"
        blocker.write_text("", encoding="utf-8")
        trace = self.trace.begin("g", {"tool_name": "Bash"}, -1, 15, blocker / "guard.jsonl")
        with contextlib.redirect_stderr(io.StringIO()):
            trace.stage("decide")
            trace.finish()

    def test_the_guard_is_marked_before_it_resolves_the_checkout(self):
        guard = load("heavy_guard_traced", SCRIPTS / "heavy_guard.py")
        seen = []

        def resolve_main(cwd, env):
            seen.extend(json.loads(m.read_text(encoding="utf-8"))["stage"]
                        for m in self.markers.glob("*.json"))
            return None

        payload = {"tool_name": "Bash", "tool_input": {"command": "cargo test"},
                   "cwd": str(self.tmp)}
        with mock.patch.object(guard._load_classify(), "resolve_main", resolve_main), \
                mock.patch("sys.stdin", io.StringIO(json.dumps(payload))):
            self.assertEqual(guard.main(), 0)
        self.assertEqual(seen, ["resolve_main"])
        self.assertEqual(list(self.markers.glob("*.json")), [])

    def test_the_dispatcher_marks_the_guard_it_is_about_to_run(self):
        hooks = SCRIPTS / "global_hooks"
        dispatcher = load("pretool_guards", hooks / "pretool-guards.py")
        dispatcher.HEAVY_GUARD = (SCRIPTS / "heavy_guard.py").as_posix()
        dispatcher.GUARDS = [((hooks / "bounded-grep.py").as_posix(), {"Bash"})]
        seen = []

        def run_guard(path, raw):
            seen.extend(json.loads(m.read_text(encoding="utf-8"))["stage"]
                        for m in self.markers.glob("*.json"))
            return 0, "", ""

        payload = {"tool_name": "Bash", "tool_input": {"command": "ls"}}
        with mock.patch.object(dispatcher, "run_guard", run_guard), \
                mock.patch("sys.stdin", io.StringIO(json.dumps(payload))):
            self.assertEqual(dispatcher.main(), 0)
        self.assertEqual(seen, ["bounded-grep.py"])
        self.assertEqual(list(self.markers.glob("*.json")), [])


if __name__ == "__main__":
    unittest.main()
