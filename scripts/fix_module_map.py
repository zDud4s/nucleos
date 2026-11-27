#!/usr/bin/env python3
"""Rewrite core/MODULE_MAP.md so its rows are one per line, unique and sorted by path.

Run after a merge that left duplicate or unsorted rows (`core/MODULE_MAP.md merge=union` in
.gitattributes keeps both sides' rows; this settles them):  python scripts/fix_module_map.py
Of two rows for one path the longer is kept; drop the stale one by hand if it was the wrong pick.
"""

import importlib.util
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
spec = importlib.util.spec_from_file_location("check_invariants", HERE / "check_invariants.py")
ci = importlib.util.module_from_spec(spec)
spec.loader.exec_module(ci)


def main(root=HERE.parent):
    path = Path(root) / "core" / "MODULE_MAP.md"
    old = path.read_bytes().decode("utf-8")
    new = ci.normalize_map(old)
    if new == old:
        print("core/MODULE_MAP.md already normalised")
        return 0
    path.write_bytes(new.encode("utf-8"))
    print("core/MODULE_MAP.md normalised")
    return 0


if __name__ == "__main__":
    sys.exit(main())
