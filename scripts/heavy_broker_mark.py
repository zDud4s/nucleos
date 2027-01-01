"""Which broker version may write the shared derived state.

Every forwarded run writes the name of its staged directory to `<state dir>/broker_current.json`.
A long-lived process that loaded an older version, or a checkout's own copy run against the same
state dir, then leaves lanes, costs, headroom and the like alone. Records a process owns (queue/,
held/, light/, progress) and the append-only history logs are never gated.

Processes running code from before this check keep writing until they end.
"""

from __future__ import annotations

import json
import os
from pathlib import Path

MARKER_FILE = "broker_current.json"


def own_stamp() -> str:
    """The directory this code runs from: the version stamp in a staged broker, and a name no
    marker holds (`scripts`) in a checkout."""
    return Path(__file__).resolve().parent.name


def _current(directory) -> str | None:
    try:
        data = json.loads((Path(directory) / MARKER_FILE).read_text(encoding="utf-8"))
        stamp = data["stamp"]
    except (OSError, ValueError, KeyError, TypeError):
        return None
    return stamp if isinstance(stamp, str) else None


def may_write(directory) -> bool:
    """False only when `directory` has a readable marker naming another version."""
    stamp = _current(directory)
    return stamp is None or stamp == own_stamp()


def claim(directory) -> None:
    """Make this version the current one of an existing state dir. Never raises."""
    stamp = own_stamp()
    if _current(directory) == stamp:
        return
    path = Path(directory) / MARKER_FILE
    tmp = path.with_name(f"{path.name}.{os.getpid()}.tmp")
    try:
        tmp.write_text(json.dumps({"stamp": stamp}), encoding="utf-8")
        for _ in range(5):  # Windows: a reader holding the target open refuses the replace
            try:
                os.replace(tmp, path)
                return
            except PermissionError:
                pass
        tmp.unlink()
    except OSError:
        pass
