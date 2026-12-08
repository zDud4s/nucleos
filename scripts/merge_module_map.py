#!/usr/bin/env python3
"""Git merge driver for the attribute `merge=union`: the union merge, then the module map fix.

`.gitattributes` marks core/MODULE_MAP.md and the generated route index `merge=union`. Git prefers
a configured driver of that name over its built-in one, so `scripts/install-hooks.sh` sets
`merge.union.driver` to run this. For core/MODULE_MAP.md the union result is then deduped, sorted
and stripped of spec references (scripts/fix_module_map.py); every other path keeps the plain
union. Where nothing is configured git's built-in union runs, so this is only ever an improvement.

Usage (as git calls it):  merge_module_map.py <ancestor> <ours> <theirs> <path>
The merged text replaces <ours>; exit 0 means merged.
"""

import importlib.util
import subprocess
import sys
from pathlib import Path

MAP_PATH = "core/MODULE_MAP.md"


def main(argv):
    ancestor, ours, theirs = argv[1:4]
    path = argv[4] if len(argv) > 4 else ""
    merged = subprocess.run(["git", "merge-file", "--union", ours, ancestor, theirs])
    if merged.returncode < 0 or merged.returncode > 127:
        return 1
    if path != MAP_PATH:
        return 0
    here = Path(__file__).resolve().parent
    spec = importlib.util.spec_from_file_location("fix_module_map", here / "fix_module_map.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    target = Path(ours)
    target.write_bytes(module.fix(target.read_bytes().decode("utf-8")).encode("utf-8"))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
