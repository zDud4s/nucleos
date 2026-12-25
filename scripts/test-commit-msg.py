#!/usr/bin/env python3
"""Cover the commit-msg hook `scripts/install-hooks.sh` writes: no co-author trailer, no local path,
English only, and a subject that says what changed.

The repo is public, so a message that cites a path on the owner's machine is a permanent leak.
Run:  python scripts/test-commit-msg.py
"""

import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
INSTALLER = ROOT / "scripts" / "install-hooks.sh"


def hook_text():
    lines = INSTALLER.read_text(encoding="utf-8").splitlines(keepends=True)
    start = lines.index("cat > \"$target/commit-msg\" <<'HOOK_EOF'\n") + 1
    end = lines.index("HOOK_EOF\n", start)
    return "".join(lines[start:end])


REFUSED = [
    "see C:/Users/someone/.nucleos/specs/a.md",
    "see C:\\Users\\someone\\x",
    "log at /c/Users/someone/x.log",
    "in /Users/someone/code/x",
    "in /home/someone/code/x",
    "cache C:/nucleos-dev/scratch/x.txt",
    "under AppData",
    "fix(core): subject\n\nbody cites (C:/Projects/nucleos/core/x.rs)",
    "Co-Authored-By: someone",
    "fix(core): ok\n\nCo-Authored-By: someone",
    # Portuguese prose, lowercase and uppercase
    "fix(core): correção do parser",
    "fix(core): parser edge case\n\nAgora não falha",
    "fix(core): parser edge case\n\nÀS VEZES FALHA",
    "fix(core): `ok` então `ok`",
    # subjects that do not say what changed
    "fix/some-branch",
    "tree/a-2026/commit_msg.v2",
    "fix/some-branch\r",
    "# comment first\nfix/some-branch",
    "merge fix/x into master",
    "merge fix/x into master\r",
    "Merge branch 'x' into master",
    # not a conventional commit title
    "Fix ticket 1044: merge master into fix/gate-unit-hang and the resolver gave up",
    "Cap MODULE_MAP rows at 300 characters and trim the long ones",
    "fix(core): stop the flood.",
    "fix(core): Stop the flood",
    "wip(core): stop the flood",
    "fix(core): " + "x" * 70,
    "fix:no space",
    "fix(Core): bad scope case",
    # the scope is required
    "fix: parser edge case",
    "feat!: drop the old installer",
    "chore: merge master into fix/x",
    "fix(): empty scope",
    # a spec date slug, spec branch or ticket slug is not a description
    "fix(core): merge spec/2026-12-14-trigger-de-decisoes-design into master",
    "chore(core): land tree-ticket-1130-1-resolve-trigger-merge",
    "fix(core): follow up 2026-12-14 design",
    # a summary that says nothing: too short, cut short, nested or open count, a contract-id fragment
    "fix(auth): contract H needs",
    "fix(tests): resolve leftover conflict markers in",
    "fix(core): drop duplicate columns from the triage (+1 (+3 more)",
    "fix(core): resolve markers in (+2 more) (+1 more)",
    "fix(core): open (paren here",
    "fix(core): stop the",
    "fix(core): parser",
]
ACCEPTED = [
    "fix(core): parser edge case",
    "fix(core): stop repeated tree notifications flooding channels",
    "feat(scripts)!: drop the old installer",
    "chore(hooks): touch core/src/x.rs and scripts/install-hooks.sh",
    "docs(core): see https://github.com/org/repo/blob/master/README.md now",
    "feat(spec-backlog): wire answered-in-spec rules 2 and 4 (+1 more)",
    "fix(core): make master green again (ticket 906)",
    "fix(core): subject line here\n\n# C:/Users/someone is a comment line git strips",
    # non-ASCII that is not Portuguese: em dash, curly quotes, ellipsis, i diaeresis, n tilde
    "fix(core): parser \u2014 \u201ccurly\u201d \u2018single\u2019\u2026 na\u00efve \u00f1 \u00fc",
    "fix(core): match the `n\u00e3o` literal",
    "fix(core): parser edge case\n\n> n\u00e3o funciona",
    "fix(core): parser edge case\n\n# n\u00e3o is in a comment",
    "fix(core): parser edge case\n\n# ------------------------ >8 ------------------------\n+n\u00e3o",
    "fix(core): parser edge case\r\n\r\n> n\u00e3o\r",
    "chore(tree): merge master into fix/x",
    "fix(core): stop core/src/x.rs from panicking",
]


def run_hook(sh, hook, msg, cwd=None):
    return subprocess.run(
        [sh, str(hook), str(msg)], capture_output=True, encoding="utf-8", errors="replace", cwd=cwd
    )


# Git-generated subjects: allowed off master, held to the conventional pattern on master.
GENERATED = [
    "Merge branch 'master' into fix/x",
    "Merge remote-tracking branch 'origin/master' into fix/x",
    'Revert "fix: parser edge case"',
    "fixup! fix: parser edge case",
    "squash! fix: parser edge case",
]


failures = []
with tempfile.TemporaryDirectory() as tmp:
    # The hook asks git for the current branch, so run it inside a scratch repo.
    repo = Path(tmp) / "repo"
    repo.mkdir()
    subprocess.run(["git", "init", "-q", "-b", "feature/x", str(repo)], check=True)
    hook = Path(tmp) / "commit-msg"
    hook.write_text(hook_text(), encoding="utf-8", newline="\n")
    sh = "C:/Program Files/Git/bin/sh.exe" if sys.platform == "win32" else "sh"
    for expect_fail, messages in ((True, REFUSED), (False, ACCEPTED)):
        for i, text in enumerate(messages):
            msg = Path(tmp) / f"msg{int(expect_fail)}{i}"
            msg.write_text(text + "\n", encoding="utf-8", newline="\n")
            code = run_hook(sh, hook, msg, repo).returncode
            if (code != 0) != expect_fail:
                failures.append(f"{'refused' if expect_fail else 'accepted'} expected: {text!r} (exit {code})")
    for branch, expect_fail in (("feature/x", False), ("master", True)):
        subprocess.run(["git", "symbolic-ref", "HEAD", f"refs/heads/{branch}"], cwd=repo, check=True)
        for i, text in enumerate(GENERATED):
            msg = Path(tmp) / f"gen-{branch[:3]}{i}"
            msg.write_text(text + "\n", encoding="utf-8", newline="\n")
            code = run_hook(sh, hook, msg, repo).returncode
            if (code != 0) != expect_fail:
                failures.append(f"{'refused' if expect_fail else 'accepted'} expected on {branch}: {text!r} (exit {code})")
    # A configured integration branch is held to the same rules, and master stays held to them.
    subprocess.run(["git", "config", "nucleos.integrationBranch", "integration"], cwd=repo, check=True)
    for branch in ("integration", "master"):
        subprocess.run(["git", "symbolic-ref", "HEAD", f"refs/heads/{branch}"], cwd=repo, check=True)
        for i, text in enumerate(GENERATED + ["merge fix/x into integration", "merge fix/x into master"]):
            msg = Path(tmp) / f"cfg-{branch[:3]}{i}"
            msg.write_text(text + "\n", encoding="utf-8", newline="\n")
            if run_hook(sh, hook, msg, repo).returncode == 0:
                failures.append(f"refused expected on {branch}: {text!r}")
    subprocess.run(["git", "symbolic-ref", "HEAD", "refs/heads/feature/x"], cwd=repo, check=True)
    # The refusal names the whole offending word.
    msg = Path(tmp) / "msg-word"
    msg.write_text("fix(core): a correção\n", encoding="utf-8", newline="\n")
    stderr = run_hook(sh, hook, msg, repo).stderr
    if "(found 'correção')" not in stderr:
        failures.append(f"offending word not named: {stderr!r}")

if failures:
    print("\n".join(failures))
    sys.exit(1)
print("commit-msg hook: ok")
