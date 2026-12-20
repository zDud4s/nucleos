#!/usr/bin/env python3
"""Pre-commit twin of core/tests/module_map.rs `the_module_map_matches_the_files_on_disk`.

Same rules as the Rust test, in a fraction of a second and without cargo or the broker:

  * the files are every `.rs` under `core/src` (bare names) and under each
    `core/crates/<name>/src` (prefixed `crates/<name>/src/`), at any depth;
  * the map is the rows of the `## Module map` section of `core/MODULE_MAP.md` only
    (`| `<file>.rs` | ...`); a row in a later section cannot vouch for a file;
  * a file on disk with no row, or a row with no file, fails.

The failure message is the Rust assertion's, verbatim in shape, so a refused commit reads like the CI
failure. The Rust test stays the authority; if the two disagree, fix this script
(scripts/test-module-map-check.py pins the agreement).

Run from anywhere:  python scripts/module_map_check.py
Exit 0 = OK. Exit 1 = the message below.
"""

import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent


def source_dirs(core):
    """`(prefix, dir)` for core/src and every core/crates/<name>/src, crates sorted by name."""
    dirs = [("", core / "src")]
    crates = core / "crates"
    if crates.is_dir():
        for name in sorted(entry.name for entry in crates.iterdir() if (entry / "src").is_dir()):
            dirs.append((f"crates/{name}/src/", crates / name / "src"))
    return dirs


def rust_files(directory):
    """Every `.rs` file under `directory` at any depth, as its path from there with `/`."""
    return sorted(
        path.relative_to(directory).as_posix()
        for path in directory.rglob("*.rs")
        if path.is_file()
    )


def mapped_files(text):
    """The `.rs` keys of the `## Module map` section's rows."""
    found = set()
    in_map = False
    for line in text.split("\n"):
        line = line.rstrip("\r")
        if line.startswith("## "):
            in_map = line[3:].startswith("Module map")
        if not in_map:
            continue
        if line.startswith("| `"):
            field, sep, _ = line[3:].partition("` |")
            if sep and field.endswith(".rs"):
                found.add(field)
    return found


def debug_list(items):
    """A list the way Rust's `{:?}` prints a `Vec<String>`: `["a", "b"]`."""
    return "[" + ", ".join('"' + item.replace("\\", "\\\\").replace('"', '\\"') + '"' for item in items) + "]"


def check(core):
    """`(on_disk_not_in_map, in_map_not_on_disk)`, each sorted. Raises when the map is unreadable."""
    # No early return for an absent map, as in the Rust test: it is tracked, so its absence is a
    # broken checkout and reading it fails loudly.
    text = (core / "MODULE_MAP.md").read_text(encoding="utf-8", errors="replace")
    mapped = mapped_files(text)
    on_disk = {
        prefix + name for prefix, directory in source_dirs(core) if directory.is_dir() for name in rust_files(directory)
    }
    return sorted(on_disk - mapped), sorted(mapped - on_disk)


def message(on_disk_not_in_map, in_map_not_on_disk):
    return (
        f"on disk but not in the map: {debug_list(on_disk_not_in_map)}\n"
        f"in the map but not on disk: {debug_list(in_map_not_on_disk)}"
    )


def main(root=ROOT):
    core = Path(root) / "core"
    try:
        missing, stale = check(core)
    except OSError as error:
        print(f"the module map should be readable: {error}", file=sys.stderr)
        return 1
    if missing or stale:
        print(message(missing, stale), file=sys.stderr)
        print(
            "Add or fix the rows in core/MODULE_MAP.md (`python scripts/fix_module_map.py` adds "
            "missing rows and follows moved files).",
            file=sys.stderr,
        )
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
