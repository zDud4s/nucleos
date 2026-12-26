#!/usr/bin/env python3
"""Print the resolved personal commit preferences, one `key=value` line each.

Same resolution as the commit-msg hook (scripts/install-hooks.sh), first hit wins per pref:
  1. env NUCLEOS_COMMIT_LANGUAGE / NUCLEOS_COMMIT_FORBID_ATTRIBUTION
  2. `git config --global nucleos.commit.language` / `nucleos.commit.forbidAttribution`
  3. user file `commit-prefs` (`language=en`, `forbid_attribution=true`) under
     %APPDATA%\\nucleos\\ on Windows, else $XDG_CONFIG_HOME/nucleos/ or ~/.config/nucleos/.
Unset language prints `language=` (no language check); unset attribution prints `forbid_attribution=false`.
No daemon needed. A POSIX shell can use it: eval "$(python scripts/commit_prefs.py)".
"""

import os
import subprocess
import sys
from pathlib import Path


def prefs_file():
    if sys.platform == "win32" and os.environ.get("APPDATA"):
        return Path(os.environ["APPDATA"]) / "nucleos" / "commit-prefs"
    xdg = os.environ.get("XDG_CONFIG_HOME")
    base = Path(xdg) if xdg else Path.home() / ".config"
    return base / "nucleos" / "commit-prefs"


def file_pref(key):
    try:
        lines = prefs_file().read_text(encoding="utf-8").splitlines()
    except OSError:
        return ""
    value = ""
    for line in lines:
        name, sep, rest = line.partition("=")
        if sep and name.strip() == key:
            value = rest.strip()
    return value


def git_pref(key):
    try:
        out = subprocess.run(
            ["git", "config", "--global", "--get", key], capture_output=True, text=True, timeout=10
        )
    except (OSError, subprocess.TimeoutExpired):
        return ""
    return out.stdout.strip() if out.returncode == 0 else ""


def resolve():
    language = (
        os.environ.get("NUCLEOS_COMMIT_LANGUAGE")
        or git_pref("nucleos.commit.language")
        or file_pref("language")
    ).lower()
    attr = (
        os.environ.get("NUCLEOS_COMMIT_FORBID_ATTRIBUTION")
        or git_pref("nucleos.commit.forbidAttribution")
        or file_pref("forbid_attribution")
    ).lower()
    return language, attr in ("true", "1", "yes", "on")


if __name__ == "__main__":
    lang, forbid = resolve()
    print(f"language={lang}")
    print(f"forbid_attribution={'true' if forbid else 'false'}")
