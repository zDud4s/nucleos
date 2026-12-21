#!/usr/bin/env python3
"""Create an empty migration with a collision-free timestamp id.

    python scripts/new-migration.py <snake_case_name>

Writes `core/migrations/<UTC YYYYMMDDHHMMSS>_<name>.sql` and prints its path. Two branches that
each run this get different ids, so they never collide the way `max + 1` numbers do. On a clash in
the same second the second is bumped until the file name is free. The legacy 4-digit files keep their
numbers; a timestamp id sorts after them, and sqlx applies any unapplied version in any order.
"""
import re
import sys
from datetime import datetime, timedelta, timezone
from pathlib import Path

DEFAULT_DIR = Path(__file__).resolve().parent.parent / "core" / "migrations"
NAME_RE = re.compile(r"^[a-z][a-z0-9]*(_[a-z0-9]+)*$")


def create(name, migrations_dir=DEFAULT_DIR, now=None):
    """Writes the file and returns its path. `now` is a callable returning an aware UTC datetime."""
    if not NAME_RE.match(name):
        raise ValueError(f"migration name must be snake_case ([a-z0-9_], starts with a letter): {name!r}")
    migrations_dir = Path(migrations_dir)
    if not migrations_dir.is_dir():
        raise FileNotFoundError(f"no migrations directory: {migrations_dir}")
    moment = (now or (lambda: datetime.now(timezone.utc)))()
    # The version (digits before `_`) must be free whatever the name, so scan existing prefixes.
    taken = {p.name.split("_", 1)[0] for p in migrations_dir.glob("*.sql")}
    while moment.strftime("%Y%m%d%H%M%S") in taken:
        moment += timedelta(seconds=1)
    path = migrations_dir / f"{moment.strftime('%Y%m%d%H%M%S')}_{name}.sql"
    with open(path, "x", encoding="utf-8", newline="\n") as handle:
        handle.write(f"-- {name}\n")
    return path


def main(argv):
    if len(argv) != 2:
        print("usage: python scripts/new-migration.py <snake_case_name>", file=sys.stderr)
        return 2
    try:
        path = create(argv[1])
    except (ValueError, OSError) as error:
        print(f"error: {error}", file=sys.stderr)
        return 1
    print(path)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
