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
    "subject\n\nbody cites (C:/Projects/nucleos/core/x.rs)",
    "Co-Authored-By: someone",
    # Portuguese prose, lowercase and uppercase
    "fix: correção do parser",
    "fix: parser\n\nAgora não falha",
    "fix: parser\n\nÀS VEZES FALHA",
    "fix: `ok` então `ok`",
    # subjects that do not say what changed
    "fix/some-branch",
    "tree/a-2026/commit_msg.v2",
    "fix/some-branch\r",
    "# comment first\nfix/some-branch",
    "merge fix/x into master",
    "merge fix/x into master\r",
    "Merge branch 'x' into master",
]
ACCEPTED = [
    "fix: parser edge case",
    "touch core/src/execution/worktree.rs and scripts/install-hooks.sh",
    "see https://github.com/org/repo/blob/master/README.md",
    "subject\n\n# C:/Users/someone is a comment line git strips",
    # non-ASCII that is not Portuguese: em dash, curly quotes, ellipsis, i diaeresis, n tilde
    "fix: parser \u2014 handle \u201ccurly\u201d and \u2018single\u2019 quotes\u2026 na\u00efve \u00f1 \u00fc",
    "fix: match the `n\u00e3o` literal",
    "fix: parser\n\n> n\u00e3o funciona",
    "fix: parser\n\n# n\u00e3o is in a comment",
    "fix: parser\n\n# ------------------------ >8 ------------------------\n+n\u00e3o",
    "fix: parser\r\n\r\n> n\u00e3o\r",
    "merge master into fix/x",
    "Merge branch 'master' into fix/x",
    "fix: stop core/src/x.rs from panicking",
]


def run_hook(sh, hook, msg):
    return subprocess.run(
        [sh, str(hook), str(msg)], capture_output=True, encoding="utf-8", errors="replace"
    )


failures = []
with tempfile.TemporaryDirectory() as tmp:
    hook = Path(tmp) / "commit-msg"
    hook.write_text(hook_text(), encoding="utf-8", newline="\n")
    sh = "C:/Program Files/Git/bin/sh.exe" if sys.platform == "win32" else "sh"
    for expect_fail, messages in ((True, REFUSED), (False, ACCEPTED)):
        for i, text in enumerate(messages):
            msg = Path(tmp) / f"msg{int(expect_fail)}{i}"
            msg.write_text(text + "\n", encoding="utf-8", newline="\n")
            code = run_hook(sh, hook, msg).returncode
            if (code != 0) != expect_fail:
                failures.append(f"{'refused' if expect_fail else 'accepted'} expected: {text!r} (exit {code})")
    # The refusal names the whole offending word.
    msg = Path(tmp) / "msg-word"
    msg.write_text("fix: a correção\n", encoding="utf-8", newline="\n")
    stderr = run_hook(sh, hook, msg).stderr
    if "(found 'correção')" not in stderr:
        failures.append(f"offending word not named: {stderr!r}")

if failures:
    print("\n".join(failures))
    sys.exit(1)
print("commit-msg hook: ok")
