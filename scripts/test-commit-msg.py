#!/usr/bin/env python3
"""Cover the commit-msg hook `scripts/install-hooks.sh` writes: no local path in a commit message.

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
]
ACCEPTED = [
    "fix: parser edge case",
    "touch core/src/execution/worktree.rs and scripts/install-hooks.sh",
    "see https://github.com/org/repo/blob/master/README.md",
    "subject\n\n# C:/Users/someone is a comment line git strips",
]

failures = []
with tempfile.TemporaryDirectory() as tmp:
    hook = Path(tmp) / "commit-msg"
    hook.write_text(hook_text(), encoding="utf-8", newline="\n")
    sh = "C:/Program Files/Git/bin/sh.exe" if sys.platform == "win32" else "sh"
    for expect_fail, messages in ((True, REFUSED), (False, ACCEPTED)):
        for i, text in enumerate(messages):
            msg = Path(tmp) / f"msg{int(expect_fail)}{i}"
            msg.write_text(text + "\n", encoding="utf-8", newline="\n")
            code = subprocess.run([sh, str(hook), str(msg)], capture_output=True, text=True).returncode
            if (code != 0) != expect_fail:
                failures.append(f"{'refused' if expect_fail else 'accepted'} expected: {text!r} (exit {code})")

if failures:
    print("\n".join(failures))
    sys.exit(1)
print("commit-msg hook: ok")
