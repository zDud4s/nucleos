#!/usr/bin/env python3
"""Measure a COPY of the NucleOS SQLite database (spec bd-agnostica-ao-tamanho, goal G5).

Usage: python scripts/db_measure.py <copy.db> [--format json|markdown] [--root-id ID]

Opens the file strictly read-only (`file:...?mode=ro&immutable=1`) and refuses the live daemon
database: the `nucleos.db` of the daemon's data directory (`NUCLEOS_DATA_DIR`, else the platform
default of `ProjectDirs::from("dev", "nucleos", "NucleOS")`), or any file with a `-wal` beside it.
`immutable=1` ignores a WAL, so a file with one is either live or an incomplete copy; neither is
measured.

Reports: the query plan of `tree_run_costs WHERE root_id = ?` and whether the predicate reaches
`runs` by key (no full SCAN of runs); per-table and per-index sizes from `dbstat` (when compiled
in), including the `run_events_fts` shadow tables; total bytes per large column with a value-size
histogram around 1/4/16/64 KiB; row counts of tree_jobs, work_nodes, verify_runs; page and
freelist counts. Stdlib only.
"""

from __future__ import annotations

import argparse
import json
import os
import sqlite3
import sys
from pathlib import Path

DB_FILE = "nucleos.db"
DATA_DIR_VAR = "NUCLEOS_DATA_DIR"
KIB = 1024
THRESHOLDS = [1 * KIB, 4 * KIB, 16 * KIB, 64 * KIB]

# The columns the spec names as blob candidates (G6). Tables or columns absent from the copy are
# skipped; tree_jobs/work_nodes JSON columns are listed by name from their migrations.
LARGE_COLUMNS = [
    ("runs", "stdout"),
    ("runs", "stderr"),
    ("run_events", "payload"),
    ("shadow_decisions", "outcome"),
    ("verify_runs", "output_tail"),
    ("tree_jobs", "manifest"),
    ("tree_jobs", "contract"),
    ("tree_jobs", "goal"),
    ("work_nodes", "goal"),
    ("work_nodes", "decisions"),
    ("work_nodes", "owned_paths"),
    ("work_nodes", "pointers"),
    ("work_nodes", "summary"),
]

# Tables whose whole-row size histogram is reported.
ROW_SIZE_TABLES = ["runs", "run_events", "shadow_decisions", "verify_runs", "tree_jobs", "work_nodes"]


class LiveDatabaseRefused(Exception):
    """The path is (or looks like) the daemon's live database."""


def default_data_dirs() -> list[Path]:
    """Where `directories::ProjectDirs::from("dev", "nucleos", "NucleOS").data_local_dir()` lands."""
    home = Path.home()
    dirs: list[Path] = []
    local = os.environ.get("LOCALAPPDATA")
    if local:
        dirs.append(Path(local) / "nucleos" / "NucleOS" / "data")
    dirs.append(home / "AppData" / "Local" / "nucleos" / "NucleOS" / "data")
    xdg = os.environ.get("XDG_DATA_HOME")
    dirs.append(Path(xdg) / "nucleos" if xdg else home / ".local" / "share" / "nucleos")
    dirs.append(home / "Library" / "Application Support" / "dev.nucleos.NucleOS")
    return dirs


def live_db_paths() -> list[Path]:
    """Every file the daemon could be using as its database. An empty override is no override."""
    dirs = default_data_dirs()
    override = os.environ.get(DATA_DIR_VAR)
    if override:
        dirs.insert(0, Path(override))
    return [d / DB_FILE for d in dirs]


def _same_file(a: Path, b: Path) -> bool:
    try:
        if a.exists() and b.exists():
            return os.path.samefile(a, b)
    except OSError:
        pass
    return os.path.normcase(os.path.abspath(a)) == os.path.normcase(os.path.abspath(b))


def check_not_live(path: Path) -> None:
    """Raise LiveDatabaseRefused when `path` is the live database or has a `-wal` beside it."""
    for live in live_db_paths():
        if _same_file(path, live):
            raise LiveDatabaseRefused(f"{path} is the daemon's live database ({live}); measure a copy")
    wal = Path(str(path) + "-wal")
    if wal.exists():
        raise LiveDatabaseRefused(
            f"{path} has a WAL beside it ({wal.name}): it is live or an incomplete copy; "
            "measure a checkpointed copy (e.g. a backups/auto-*.db)"
        )


def open_read_only(path: Path) -> sqlite3.Connection:
    check_not_live(path)
    if not path.is_file():
        raise FileNotFoundError(path)
    uri = path.resolve().as_uri() + "?mode=ro&immutable=1"
    return sqlite3.connect(uri, uri=True)


def _tables(conn: sqlite3.Connection) -> set[str]:
    return {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type IN ('table','view')")}


def _columns(conn: sqlite3.Connection, table: str) -> set[str]:
    return {r[1] for r in conn.execute(f'PRAGMA table_info("{table}")')}


def query_plan(conn: sqlite3.Connection, root_id: str) -> dict:
    if "tree_run_costs" not in _tables(conn):
        return {"available": False, "reason": "no tree_run_costs view"}
    rows = conn.execute(
        "EXPLAIN QUERY PLAN SELECT * FROM tree_run_costs WHERE root_id = ?", (root_id,)
    ).fetchall()
    details = [r[3] for r in rows]
    return {"available": True, "plan": details, **classify_plan(details)}


# Aliases of the view definitions (migration 0270): runs r, work_nodes n, work_node_runs h.
_RUNS = {"runs", "r"}
_TREE_TABLES = {"work_nodes", "n", "work_node_runs", "h"}


def classify_plan(details: list[str]) -> dict:
    """`SCAN x` is a whole-table (or whole-index, even covering) walk; `SEARCH x ...` is keyed."""
    scanned = {d.split()[1] for d in details if d.startswith("SCAN ") and len(d.split()) > 1}
    full_scan_runs = bool(scanned & _RUNS)
    full_scan_tree = bool(scanned & _TREE_TABLES)
    root_searched = any(d.startswith("SEARCH ") and "root_id=?" in d for d in details)
    return {
        "full_scan_of_runs": full_scan_runs,
        "full_scan_of_tree_tables": full_scan_tree,
        "root_id_searched_by_index": root_searched,
        "predicate_pushed": root_searched and not full_scan_runs and not full_scan_tree,
    }


def dbstat_sizes(conn: sqlite3.Connection) -> dict:
    try:
        rows = conn.execute(
            "SELECT name, SUM(pgsize), COUNT(*) FROM dbstat GROUP BY name ORDER BY SUM(pgsize) DESC"
        ).fetchall()
    except sqlite3.DatabaseError as error:
        return {"available": False, "reason": f"dbstat unavailable: {error}"}
    master = conn.execute("SELECT name, type, tbl_name FROM sqlite_master")
    kinds = {name: (kind, owner) for name, kind, owner in master}
    objects = []
    for name, size, pages in rows:
        kind, owner = kinds.get(name, ("internal", name))
        objects.append({"name": name, "type": kind, "table": owner, "bytes": size, "pages": pages})
    fts = [o for o in objects if o["name"] == "run_events_fts" or o["name"].startswith("run_events_fts_")]
    return {
        "available": True,
        "objects": objects,
        "run_events_fts_bytes": sum(o["bytes"] for o in fts),
        "run_events_fts_objects": fts,
    }


def _bucket_names() -> list[str]:
    names = [f"< {THRESHOLDS[0] // KIB} KiB"]
    for low, high in zip(THRESHOLDS, THRESHOLDS[1:]):
        names.append(f"{low // KIB}-{high // KIB} KiB")
    names.append(f">= {THRESHOLDS[-1] // KIB} KiB")
    return names


def _histogram(conn: sqlite3.Connection, size_expr: str, table: str) -> list[dict]:
    t = THRESHOLDS
    sql = f"""
        SELECT CASE WHEN s < {t[0]} THEN 0 WHEN s < {t[1]} THEN 1 WHEN s < {t[2]} THEN 2
                    WHEN s < {t[3]} THEN 3 ELSE 4 END AS b, COUNT(*), COALESCE(SUM(s), 0)
        FROM (SELECT {size_expr} AS s FROM "{table}") GROUP BY b ORDER BY b"""
    found = {b: (n, total) for b, n, total in conn.execute(sql)}
    return [
        {"bucket": name, "rows": found.get(i, (0, 0))[0], "bytes": found.get(i, (0, 0))[1]}
        for i, name in enumerate(_bucket_names())
    ]


def _len(col: str) -> str:
    return f'COALESCE(LENGTH(CAST("{col}" AS BLOB)), 0)'


def column_sizes(conn: sqlite3.Connection) -> list[dict]:
    tables = _tables(conn)
    out = []
    for table, col in LARGE_COLUMNS:
        if table not in tables or col not in _columns(conn, table):
            continue
        rows, total, biggest = conn.execute(
            f'SELECT COUNT(*), COALESCE(SUM({_len(col)}), 0), COALESCE(MAX({_len(col)}), 0) FROM "{table}"'
        ).fetchone()
        out.append({
            "table": table,
            "column": col,
            "rows": rows,
            "total_bytes": total,
            "max_bytes": biggest,
            "histogram": _histogram(conn, _len(col), table),
        })
    return out


def row_sizes(conn: sqlite3.Connection) -> list[dict]:
    tables = _tables(conn)
    out = []
    for table in ROW_SIZE_TABLES:
        if table not in tables:
            continue
        cols = sorted(_columns(conn, table))
        if not cols:
            continue
        expr = " + ".join(_len(c) for c in cols)
        out.append({"table": table, "histogram": _histogram(conn, expr, table)})
    return out


def row_counts(conn: sqlite3.Connection) -> dict:
    tables = _tables(conn)
    counts: dict = {}
    if "tree_jobs" in tables:
        counts["tree_jobs_by_state"] = dict(
            conn.execute("SELECT state, COUNT(*) FROM tree_jobs GROUP BY state ORDER BY state").fetchall()
        )
    if "work_nodes" in tables:
        closed, open_ = conn.execute(
            "SELECT COALESCE(SUM(closed_at IS NOT NULL), 0), COALESCE(SUM(closed_at IS NULL), 0) FROM work_nodes"
        ).fetchone()
        counts["work_nodes"] = {"closed": closed, "open": open_}
        counts["work_nodes_by_status"] = dict(
            conn.execute("SELECT status, COUNT(*) FROM work_nodes GROUP BY status ORDER BY status").fetchall()
        )
    if "verify_runs" in tables:
        counts["verify_runs"] = conn.execute("SELECT COUNT(*) FROM verify_runs").fetchone()[0]
    for table in ("runs", "run_events", "shadow_decisions"):
        if table in tables:
            counts[table] = conn.execute(f'SELECT COUNT(*) FROM "{table}"').fetchone()[0]
    return counts


def pages(conn: sqlite3.Connection) -> dict:
    page_size = conn.execute("PRAGMA page_size").fetchone()[0]
    page_count = conn.execute("PRAGMA page_count").fetchone()[0]
    freelist = conn.execute("PRAGMA freelist_count").fetchone()[0]
    return {
        "page_size": page_size,
        "page_count": page_count,
        "freelist_count": freelist,
        "file_bytes": page_size * page_count,
        "freelist_bytes": page_size * freelist,
        "auto_vacuum": conn.execute("PRAGMA auto_vacuum").fetchone()[0],
    }


def measure(path: Path, root_id: str | None = None) -> dict:
    conn = open_read_only(path)
    try:
        if root_id is None:
            root = None
            if "work_nodes" in _tables(conn):
                root = conn.execute(
                    "SELECT root_id FROM work_nodes GROUP BY root_id ORDER BY COUNT(*) DESC LIMIT 1"
                ).fetchone()
            root_id = root[0] if root else "none"
        return {
            "database": str(path),
            "sqlite_version": sqlite3.sqlite_version,
            "pages": pages(conn),
            "tree_run_costs_plan": {"root_id": root_id, **query_plan(conn, root_id)},
            "row_counts": row_counts(conn),
            "dbstat": dbstat_sizes(conn),
            "large_columns": column_sizes(conn),
            "row_sizes": row_sizes(conn),
        }
    finally:
        conn.close()


def _mib(n: int) -> str:
    return f"{n / (1024 * 1024):.1f} MiB"


def to_markdown(report: dict) -> str:
    p = report["pages"]
    lines = [
        f"# DB measurement: `{report['database']}`",
        "",
        f"SQLite {report['sqlite_version']}; page_size {p['page_size']}, page_count {p['page_count']} "
        f"({_mib(p['file_bytes'])}), freelist_count {p['freelist_count']} ({_mib(p['freelist_bytes'])}), "
        f"auto_vacuum {p['auto_vacuum']}.",
        "",
        "## tree_run_costs WHERE root_id = ?",
        "",
    ]
    plan = report["tree_run_costs_plan"]
    if plan.get("available"):
        lines += [f"    {d}" for d in plan["plan"]]
        lines += [
            "",
            f"- full scan of runs: {plan['full_scan_of_runs']}",
            f"- full scan of work_nodes / work_node_runs: {plan['full_scan_of_tree_tables']}",
            f"- root_id searched by index: {plan['root_id_searched_by_index']}",
            f"- predicate pushed into the view: {plan['predicate_pushed']}",
        ]
    else:
        lines.append(f"- not available: {plan.get('reason')}")
    lines += ["", "## Row counts", "", "```json", json.dumps(report["row_counts"], indent=2), "```", ""]
    lines += ["## Sizes (dbstat)", ""]
    stat = report["dbstat"]
    if stat["available"]:
        lines += [f"run_events_fts total (with shadow tables): {_mib(stat['run_events_fts_bytes'])}", ""]
        lines += ["| object | type | table | size | pages |", "|---|---|---|---:|---:|"]
        lines += [
            f"| {o['name']} | {o['type']} | {o['table']} | {_mib(o['bytes'])} | {o['pages']} |"
            for o in stat["objects"]
        ]
    else:
        lines.append(f"- {stat['reason']}")
    lines += ["", "## Large columns", ""]
    header = " | ".join(_bucket_names())
    lines += [
        f"| column | rows | total | max | {header} |",
        "|---|---:|---:|---:|" + "---:|" * len(THRESHOLDS + [0]),
    ]
    for c in report["large_columns"]:
        cells = " | ".join(f"{h['rows']} / {_mib(h['bytes'])}" for h in c["histogram"])
        lines.append(
            f"| {c['table']}.{c['column']} | {c['rows']} | {_mib(c['total_bytes'])} | "
            f"{c['max_bytes']} B | {cells} |"
        )
    lines += ["", "## Row sizes (all columns)", ""]
    lines += [f"| table | {header} |", "|---|" + "---:|" * len(THRESHOLDS + [0])]
    for r in report["row_sizes"]:
        cells = " | ".join(f"{h['rows']} / {_mib(h['bytes'])}" for h in r["histogram"])
        lines.append(f"| {r['table']} | {cells} |")
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("database", type=Path, help="path to a COPY of the database")
    parser.add_argument("--format", choices=("json", "markdown"), default="markdown")
    parser.add_argument("--root-id", help="root_id for the query plan (default: the largest tree)")
    args = parser.parse_args(argv)
    try:
        report = measure(args.database, args.root_id)
    except LiveDatabaseRefused as error:
        print(f"refused: {error}", file=sys.stderr)
        return 2
    except FileNotFoundError as error:
        print(f"no such database: {error}", file=sys.stderr)
        return 1
    print(json.dumps(report, indent=2) if args.format == "json" else to_markdown(report), end="")
    return 0


if __name__ == "__main__":
    sys.exit(main())
