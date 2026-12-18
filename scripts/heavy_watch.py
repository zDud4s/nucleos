"""Live, read-only view of the heavy-command broker (scripts/heavy.py).

    python scripts/heavy_watch.py [--interval 2]

One block per running job, labelled by the last digits of its broker pid (#4821): its
phases (prepare -> compile -> test) with the current one marked, cargo's own progress as the
broker reads it from the job's output (units compiled out of the total, then the test binary
and tests run), the target slot it leased and the rustc processes it spawned. Worktree locks
show their holder and the waiters behind it, with the time left before a waiter gives up
with exit 75. Queued jobs show why they wait and how long the same command took before,
from the broker's log. The slot list names jobs by the same label; ALERTS and HEALTH
summarise what needs attention; rustc outside any broker job is listed apart. Never reaps,
never writes: it reads the state files `heavy.py status` reads. Ctrl+C to leave.
"""
from __future__ import annotations

import argparse
import datetime
import functools
import json
import os
import re
import shutil
import statistics
import sys
import threading
import time
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
import heavy  # noqa: E402
import tree_view  # noqa: E402
import broker_view  # noqa: E402

try:
    import psutil
except ImportError:  # the broker view still works without the process panels
    psutil = None

RESET, DIM, BOLD = "\x1b[0m", "\x1b[2m", "\x1b[1m"
ANSI = re.compile(r"\x1b\[[0-9;?]*[A-Za-z]")
GREEN, YELLOW, RED, CYAN = "\x1b[32m", "\x1b[33m", "\x1b[31m", "\x1b[36m"
# Prefixes a job's rustc line with its rank, so `fit` can drop the least useful ones first
# when the frame is taller than the terminal; it never reaches the screen.
RUSTC_MARK = "\x1f"
# `cargo clippy` compiles through clippy-driver, not rustc.
COMPILERS = {"rustc.exe", "clippy-driver.exe", "rustc", "clippy-driver"}
# One colour per job number, reused wherever that job is named (its block, the slot list).
JOB_COLOURS = ["\x1b[36m", "\x1b[35m", "\x1b[34m", "\x1b[33m"]


def short_wt(path) -> str:
    """The worktree's name. A held record carries the directory the command ran from (often
    `<worktree>/core`), so walk up to the checkout root: the slot list names the root."""
    if not path:
        return "-"
    p = Path(str(path))
    for c in (p, *p.parents) if p.is_absolute() else ():
        if (c / ".git").exists():
            return c.name
    return p.name or str(path)


def short_argv(rec: dict, width: int = 60) -> str:
    args = [str(a) for a in rec.get("argv") or []]
    if args:
        # The interpreter's full path is noise; its file name says what runs.
        args[0] = Path(args[0]).name
    argv = " ".join(args)
    return argv if len(argv) <= width else argv[: width - 1] + "…"


def age_s(path: Path, rec: dict) -> int:
    try:
        if isinstance(rec.get("acquired"), (int, float)):
            return max(0, int(time.time() - rec["acquired"]))
        return int(time.time() - path.stat().st_mtime)
    except OSError:
        return 0


def fmt_age(s: float) -> str:
    s = int(s)
    if s < 60:
        return f"{s}s"
    if s < 3600:
        return f"{s // 60}m{s % 60:02d}"
    if s < 86400:
        return f"{s // 3600}h{s % 3600 // 60:02d}"
    return f"{s // 86400}d"


def bar(used: int, total: int) -> str:
    cells = "".join(
        (RED if used >= total else YELLOW) + "█" + RESET if i < used else DIM + "░" + RESET
        for i in range(total))
    return f"{cells} {used}/{total}"


def meter(done: int, total: int, width: int = 24) -> str:
    frac = min(1.0, done / total) if total else 0.0
    filled = int(frac * width)
    return (f"[{CYAN}{'█' * filled}{RESET}{DIM}{'░' * (width - filled)}{RESET}] "
            f"{int(frac * 100):>3}%")


def label(pid) -> str:
    """A job's name on screen: the last four digits of its broker pid, stable across frames."""
    return "#" + str(pid)[-4:] if pid else "#?"


def colour_of(pid) -> str:
    try:
        return JOB_COLOURS[int(pid) % len(JOB_COLOURS)]
    except (TypeError, ValueError):
        return JOB_COLOURS[0]


def tag(pid) -> str:
    return f"{colour_of(pid)}{BOLD}{label(pid)}{RESET}"


# ------------------------------------------------------------------ locks

def read_lock_raw(path: Path) -> dict | None:
    """A lock record exactly as written; unlike heavy._read_lock it never unlinks."""
    try:
        rec = json.loads(Path(path).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return rec if isinstance(rec, dict) else None


def worktree_locks(d: Path) -> list[dict]:
    """Every worktree lock with its liveness, age and waiters (by priority, then arrival)."""
    out = []
    for path in sorted((Path(d) / "wt").glob("*.lock")):
        rec = read_lock_raw(path) or {}
        wdir = path.with_name(path.name[:-5] + ".waiters")
        waiters = [(heavy._wkey(f)[0], age_s(f, {}), wrec)
                   for f, wrec in sorted(heavy._entries(wdir, reap=False),
                                         key=lambda it: heavy._wkey(it[0]))]
        out.append({"path": path, "rec": rec,
                    "alive": heavy.is_alive(rec.get("pid"), rec.get("ctime")),
                    "age": age_s(path, rec), "waiters": waiters})
    return out


def waiter_cap(rec: dict) -> float:
    """How long this waiter is assumed to wait before giving up with exit 75: inf (no cap)
    unless NUCLEOS_HEAVY_WAIT_MAX is set; the record does not carry the caller's own flag."""
    return heavy.wait_max_s(None, rec.get("agent"))


def exit75_in(age: float, cap: float) -> float | None:
    """Seconds until the wait cap, only once it is within a minute."""
    return max(0, cap - age) if age > cap - 60 else None


def is_warm(rec: dict) -> bool:
    return bool(rec.get("warm") or rec.get("agent") == "warm")


def badges(rec: dict) -> str:
    out = []
    if rec.get("hold"):
        out.append("GATE")
    if is_warm(rec):
        out.append("WARM")
    out.append(f"prio {heavy._int_prio(rec.get('prio'))}")
    return "  ".join(out)


# ------------------------------------------------------------------ health

@functools.lru_cache(maxsize=65536)
def _ts_epoch(ts: str) -> float | None:
    # strptime costs ~20 us a call and a frame parses ~80k stamps (~2 s); fromisoformat is
    # ~20x faster and the cache makes a stamp seen on an earlier frame free.
    try:
        d = datetime.datetime.fromisoformat(ts)
        if d.tzinfo is None:
            return None
        return d.timestamp()
    except ValueError:
        pass
    try:
        return datetime.datetime.strptime(ts, "%Y-%m-%dT%H:%M:%S%z").timestamp()
    except ValueError:
        return None


def ts_epoch(ts) -> float | None:
    return _ts_epoch(ts) if isinstance(ts, str) else None


def dynamic_state(held: list, cap: int | None = None) -> dict | None:
    """What dynamic admission sees right now, or None when the broker decides by weight
    (`static`/`shadow`) or the probe is unreadable (it then falls back to weight too).

    `short` lists the conditions that hold the head back, each with its threshold, so the view
    says why nothing starts ("idle 0.6 < 1.0 cores") instead of a weight sum the broker ignores.
    `cap` is the job ceiling for `short`; None sizes it from this probe, as the broker does. The
    ceiling used is returned as "cap"."""
    hc = heavy._cost_mod()
    if hc is None or hc.admission_mode() != "dynamic":
        return None
    p = hc.dynamic_probe()
    if not isinstance(p, dict) or not isinstance(p.get("avail_mb"), (int, float)):
        return None
    avail = float(p["avail_mb"])
    busy, logical = p.get("busy_cores"), p.get("logical")
    # Same figure the broker decides on: net of the held jobs' not-yet-used predicted cores.
    idle = hc.effective_idle(logical, busy, hc.held_pred_cores(held))
    try:
        since = time.time() - max(f.stat().st_mtime for f, _ in held)
    except (OSError, ValueError):
        since = float("inf")
    min_avail = hc.min_avail_mb(p)
    min_idle = hc._env_pos("NUCLEOS_HEAVY_MIN_IDLE_CORES", 1.0)
    settle = hc.settle_s()
    if cap is None:
        cap = hc.dynamic_max_jobs(p)
    settle_on = hc.settle_needed(avail, idle, p) or len(held) >= hc.SETTLE_ALWAYS_HELD
    short = []
    if held:
        if len(held) >= cap:
            short.append(f"jobs {len(held)}/{cap}")
        if avail < min_avail:
            short.append(f"RAM {avail / 1024:.1f} < {min_avail / 1024:.1f} GB")
        if idle is not None and idle < min_idle:
            short.append(f"idle {idle:.1f} < {min_idle:.1f} cores")
        if since < settle and settle_on:
            short.append(f"settle {since:.0f}s < {settle:.0f}s")
    return {"avail_mb": avail, "idle": idle, "since": since, "min_avail_mb": min_avail,
            "min_idle": min_idle, "settle": settle, "settle_on": settle_on, "short": short, "cap": cap}


def queue_reason(pos: int, rec: dict, used: int, cap: int, dyn: dict | None = None) -> str:
    need = int(rec.get("weight") or 1)
    free = max(0, cap - used)
    head = f"token (free {free}/{cap}, needs {need}"
    if dyn is not None:
        if pos > 1:
            if not dyn["short"] and used + need <= cap:
                # It fits: the head's admission grants it in the same pass (batch grant).
                return f"its turn ({pos - 1} ahead); room is free, granted with the head"
            return f"its turn ({pos - 1} ahead)"
        if dyn["short"]:
            reason = "room: " + ", ".join(dyn["short"])
        else:
            reason = "room: admitting"
        if used + need > cap:
            # A waiter still on a broker from before dynamic admission decides by weight.
            reason += f" {DIM}(a weight-based broker: free {free}/{cap}, needs {need}){RESET}"
        return reason
    if pos == 1 and used + need > cap:
        return f"{head}): {used + need - cap} weight must be freed"
    if pos == 1:
        return f"{head}): admitting"
    return f"{head}, {pos - 1} ahead)"


def retries(rec: dict, rows: list[dict], now: float, window: float = 3600) -> int:
    """Exit-75 rows of the same argv inside the window: how often this command gave up."""
    key = heavy._log_argv([str(a) for a in rec.get("argv") or []])
    n = 0
    for r in rows:
        t = ts_epoch(r.get("ts"))
        if (r.get("exit") == heavy.EXIT_QUEUE_TIMEOUT and r.get("argv") == key
                and t is not None and now - t <= window):
            n += 1
    return n


def read_jsonl_tail(d: Path, name: str, max_bytes: int = 262144) -> list[dict]:
    """The dict rows in the last `max_bytes` of `<state>/<name>` (a cut first line is skipped
    as unparsable). Missing or unreadable file: no rows."""
    try:
        with open(Path(d) / name, "rb") as fh:
            fh.seek(0, os.SEEK_END)
            fh.seek(max(0, fh.tell() - max_bytes))
            data = fh.read()
    except OSError:
        return []
    rows = []
    for line in data.splitlines():
        try:
            row = json.loads(line)
        except ValueError:
            continue
        if isinstance(row, dict):
            rows.append(row)
    return rows


def read_mutex_tail(d: Path, max_bytes: int = 262144) -> list[dict]:
    return read_jsonl_tail(d, "mutex.jsonl", max_bytes)


def _num(v) -> float | None:
    return float(v) if isinstance(v, (int, float)) and not isinstance(v, bool) else None


def frozen_for(rec: dict, now: float) -> float | None:
    """Seconds a held job has been frozen by the broker (RAM below the floor), 0 when the
    record only says True, None when it is not frozen."""
    sus = rec.get("suspended")
    if sus is True:
        return 0.0
    t = _num(sus)
    return max(0.0, now - t) if t else None


def mem_compact(rec: dict) -> str:
    """`RAM 12.8 of 12.9G`: the peak so far against the predicted peak, from the held record.
    Shown only once the peak reaches half the prediction (below that it says nothing worth
    reading); red once it passes the prediction."""
    pred, peak = _num(rec.get("pred_mem_mb")), _num(rec.get("peak_mb_so_far"))
    if pred is None or peak is None or pred <= 0 or peak < pred / 2:
        return ""
    colour = RED if peak > pred else DIM
    return f"{colour}RAM {peak / 1024:.1f} of {pred / 1024:.1f}G{RESET}"


EXIT_WORDS = {heavy.EXIT_QUEUE_TIMEOUT: "gave up 75", 76: "stalled 76"}


def recent_runs(d: Path, n: int = 6) -> list[dict]:
    """The last `n` finished runs of the broker log (tail-read), oldest first."""
    rows = [r for r in read_jsonl_tail(d, "log.jsonl", 262144) if r.get("end")]
    return rows[-n:]


def denial_counts(d: Path, now: float, window: float = 3600) -> list[tuple[str, int]]:
    """Admission denial reasons over the window, most frequent first."""
    counts: dict[str, int] = {}
    for r in read_jsonl_tail(d, "denials.jsonl", 262144):
        t = _num(r.get("ts"))
        if t is None or now - t > window:
            continue
        adm = r.get("adm")
        why = adm.get("why") if isinstance(adm, dict) else None
        for w in why if isinstance(why, list) else []:
            counts[str(w)] = counts.get(str(w), 0) + 1
    return sorted(counts.items(), key=lambda kv: (-kv[1], kv[0]))


SPARK = "▁▂▃▄▅▆▇█"


def disk_header(d: Path, now: float, max_age: float = 60) -> str:
    """` disk 26% ▁▂▅` for the header, empty when disk.json is missing, corrupt or stale."""
    try:
        rec = json.loads((Path(d) / "disk.json").read_text(encoding="utf-8"))
        pct, ts = float(rec["busy_pct"]), float(rec["ts"])
    except (OSError, ValueError, KeyError, TypeError):
        return ""
    if now - ts > max_age:
        return ""
    hist = rec.get("hist")
    vals = []
    for pt in (hist if isinstance(hist, list) else [])[-10:]:
        try:
            vals.append(float(pt[1]))
        except (TypeError, ValueError, IndexError):
            continue
    spark = "".join(SPARK[max(0, min(7, int(v / 100 * 8)))] for v in vals)
    colour = RED if pct >= 85 else (YELLOW if pct >= 60 else GREEN)
    return f"   disk {colour}{pct:.0f}%{RESET}" + (f" {colour}{spark}{RESET}" if spark else "")


# failfirst records by file: path -> (mtime, rec), so a frame stats files and parses only
# what changed.
_failfirst_cache: dict = {}


def failed_last_time(d: Path, rec: dict) -> str:
    """`first id (+N more)` of the tests that failed last time for this worktree + argv, or
    "" (no record, or it names no test)."""
    wt, argv = rec.get("worktree"), [str(a) for a in rec.get("argv") or []]
    if not wt or not argv:
        return ""
    ff_dir = Path(d) / "failfirst"
    found = None
    try:
        import heavy_failfirst  # type: ignore
        found = ff_dir / f"{heavy_failfirst._key(str(wt), argv)}.json"
        if not found.exists():
            found = None
    except Exception:  # fall back to scanning the records
        pass
    candidates = [found] if found else []
    if not candidates:
        try:
            candidates = list(ff_dir.glob("*.json"))
        except OSError:
            return ""
    norm = os.path.normcase(os.path.normpath(str(wt)))
    for path in candidates:
        try:
            mt = path.stat().st_mtime
            cached = _failfirst_cache.get(path)
            if cached is None or cached[0] != mt:
                cached = (mt, json.loads(path.read_text(encoding="utf-8")))
                _failfirst_cache[path] = cached
        except (OSError, ValueError):
            continue
        r = cached[1]
        if not isinstance(r, dict) or not isinstance(r.get("ids"), list) or not r["ids"]:
            continue
        if (os.path.normcase(os.path.normpath(str(r.get("worktree")))) == norm
                and [str(a) for a in r.get("argv") or []] == argv):
            ids = r["ids"]
            return str(ids[0]) + (f" (+{len(ids) - 1} more)" if len(ids) > 1 else "")
    return ""


def health(rows: list[dict], mutex_rows: list[dict], now: float, window: float = 3 * 3600) -> dict:
    def recent(r: dict) -> bool:
        t = ts_epoch(r.get("ts"))
        return t is not None and now - t <= window

    runs = [r for r in rows if recent(r)]
    waits = [r["wait_token_s"] for r in runs
             if r.get("exit") != heavy.EXIT_QUEUE_TIMEOUT
             and isinstance(r.get("wait_token_s"), (int, float))]
    events = [m.get("event") for m in mutex_rows if recent(m)]
    return {
        "runs": len(runs),
        "exit75": sum(1 for r in runs if r.get("exit") == heavy.EXIT_QUEUE_TIMEOUT),
        "exit101": sum(1 for r in runs if r.get("exit") == 101),
        "wait_token_med": statistics.median(waits) if waits else None,
        "mutex_slow": events.count("slow"),
        "mutex_timeout": events.count("timeout"),
    }


# ------------------------------------------------------------------ layout

def visible_len(s: str) -> int:
    return len(ANSI.sub("", s))


def clip(line: str, cols: int) -> str:
    """Cut a line to `cols` columns, keeping escapes whole; a cut ends in `…` and a reset."""
    if visible_len(line) <= cols:
        return line
    out, seen, i = [], 0, 0
    while i < len(line):
        m = ANSI.match(line, i)
        if m:
            out.append(m.group())
            i = m.end()
            continue
        if seen >= cols - 1:
            out.append("…" + RESET)
            return "".join(out)
        out.append(line[i])
        seen += 1
        i += 1
    return "".join(out)


# ------------------------------------------------------------------ history

# The broker log only grows: parse only the bytes appended since the last frame (an offset) and
# start over only when the file shrank. A frame never re-reads the whole log.
_history_cache: dict = {"size": -1, "rows": []}


def history() -> list[dict]:
    path = heavy.state_dir() / "log.jsonl"
    try:
        size = path.stat().st_size
    except OSError:
        return []
    cache = _history_cache
    if size == cache["size"]:
        return cache["rows"]
    start = cache["size"] if 0 <= cache["size"] < size else 0
    rows = cache["rows"] if start else []
    try:
        with open(path, "rb") as f:
            f.seek(start)
            chunk = f.read(size - start)
    except OSError:
        return rows
    cut = chunk.rfind(b"\n") + 1  # a half-written last line waits for the next frame
    for line in chunk[:cut].splitlines():
        try:
            rows.append(json.loads(line))
        except ValueError:
            continue
    cache["size"], cache["rows"] = start + cut, rows
    return rows


def _past_runs(rec: dict, field: str) -> tuple[list[dict], str]:
    """Earlier runs of the same argv that recorded `field`: the last few in this worktree
    when there are at least two, else the last ones anywhere."""
    key = heavy._log_argv([str(a) for a in (rec.get("argv") or [])])
    rows = [r for r in history() if r.get("argv") == key
            and r.get("exit") not in (heavy.EXIT_QUEUE_TIMEOUT, heavy.EXIT_STALLED)
            and isinstance(r.get(field), (int, float)) and r[field] > 0]
    wt = heavy._real(rec.get("worktree") or "")
    here = [r for r in rows if heavy._real(r.get("worktree") or "") == wt][-5:]
    return (here, "this worktree") if len(here) >= 2 else (rows[-15:], "any worktree")


# ------------------------------------------------------------------ sessions

# session id -> (checked at, title); a title changes rarely, a transcript can be 100+ MB.
_titles: dict[str, tuple[float, str]] = {}
_TITLE_TYPES = ("custom-title", "ai-title")


def _claude_projects() -> Path:
    base = os.environ.get("CLAUDE_CONFIG_DIR")
    return (Path(base) if base else Path.home() / ".claude") / "projects"


def _title_in(lines: list[bytes]) -> str | None:
    """The newest title among transcript lines: a name given with /rename beats the one
    Claude Code generates, which is what the VS Code session list shows otherwise."""
    found: dict[str, str] = {}
    for raw in lines:
        if b"-title" not in raw:
            continue
        try:
            rec = json.loads(raw)
        except ValueError:
            continue
        kind = rec.get("type")
        if kind in _TITLE_TYPES:
            title = rec.get("customTitle") or rec.get("aiTitle") or rec.get("title")
            if isinstance(title, str) and title.strip():
                found[kind] = title.strip()
    return next((found[k] for k in _TITLE_TYPES if k in found), None)


def _first_prompt(head: list[bytes]) -> str | None:
    for raw in head:
        try:
            rec = json.loads(raw)
        except ValueError:
            continue
        if rec.get("type") != "user":
            continue
        content = (rec.get("message") or {}).get("content")
        if isinstance(content, list):
            content = next((c.get("text") for c in content
                            if isinstance(c, dict) and c.get("type") == "text"), None)
        if isinstance(content, str) and content.strip() and not content.startswith("<"):
            return content.strip().splitlines()[0]
    return None


_paths: dict[str, Path] = {}


def _transcripts(sid: str) -> list[Path]:
    """A session's transcript: the path found once is reused, so the project dirs are globbed
    once per session rather than at every refresh."""
    known = _paths.get(sid)
    if known is not None and known.exists():
        return [known]
    found = list(_claude_projects().glob(f"*/{sid}.jsonl"))
    if found:
        _paths[sid] = found[0]
    return found


def session_title(sid: str) -> str | None:
    hit = _titles.get(sid)
    # A found title is kept for minutes (it changes only on /rename); a miss is retried sooner.
    if hit and time.time() - hit[0] < (300 if hit[1] else 30):
        return hit[1] or None
    title = None
    for path in _transcripts(sid):
        try:
            with open(path, "rb") as f:
                size = f.seek(0, 2)
                f.seek(max(0, size - 2**21))
                title = _title_in(f.read().splitlines())
                if not title:
                    f.seek(0)
                    head = f.read(2**18).splitlines()
                    title = _title_in(head) or _first_prompt(head)
        except OSError:
            continue
        if title:
            break
    _titles[sid] = (time.time(), title or "")
    return title


def session_label(rec: dict, width: int = 56) -> str:
    """Who asked for this job: the Claude Code session's title and short id, marked when a
    subagent of it ran the command; or where it came from when no session did."""
    sid = rec.get("session")
    agent = rec.get("agent")
    if not sid:
        if agent:
            return f"{DIM}agent {agent}, session unknown (started before the broker recorded it){RESET}"
        return f"{DIM}no Claude session (terminal, daemon gate or CI){RESET}"
    title = session_title(str(sid)) or "untitled"
    if len(title) > width:
        title = title[: width - 1] + "…"
    sub = f"  {YELLOW}subagent {str(agent)[:8]}{RESET}" if agent and agent != "main" else ""
    return f"{BOLD}{title}{RESET}  {DIM}{str(sid)[:8]}{RESET}{sub}"


# ------------------------------------------------------------------ phases

def read_progress(pid) -> dict:
    """What the broker read from this job's own output (heavy.py `_write_progress`).
    Empty for a job that is not cargo, or that started under a broker without it."""
    try:
        return json.loads((heavy.state_dir() / "progress" / str(pid)).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}


def phases_of(argv: list) -> list[str]:
    args = [str(a) for a in argv]
    if not args or not Path(args[0]).stem.lower().startswith("cargo"):
        return ["run"]
    words = [a for a in args[1:] if not a.startswith(("-", "+"))][:2]
    runs_tests = (words[:1] in (["test"], ["t"], ["bench"])
                  or words in (["nextest", "run"], ["nextest", "r"]))
    if runs_tests and "--no-run" not in args:
        return ["prepare", "compile", "test"]
    return ["prepare", "compile"]


def current_phase(phases: list[str], prog: dict) -> str:
    if phases == ["run"]:
        return "run"
    if (prog.get("binary") or prog.get("runner") == "nextest") and "test" in phases:
        return "test"
    if prog.get("units_total"):
        return "compile"
    return "prepare"


# ------------------------------------------------------------------ processes

def rustc_info(p, primed: dict) -> dict | None:
    """Crate, uptime, cpu and memory of one rustc compiling a crate; None for anything
    else, cargo's `rustc -vV` probes included."""
    try:
        if p.name().lower() not in COMPILERS:
            return None
        cmd = p.cmdline()
        if "--crate-name" not in cmd:
            return None
        if p.pid not in primed:
            primed[p.pid] = p
            p.cpu_percent(None)
            cpu = None
        else:
            cpu = primed[p.pid].cpu_percent(None) / (psutil.cpu_count() or 1)
        out = cmd[cmd.index("--out-dir") + 1] if "--out-dir" in cmd else ""
        return {
            "crate": cmd[cmd.index("--crate-name") + 1] + (" (test)" if "--test" in cmd else "")
                     + (" [clippy]" if "clippy" in p.name().lower() else ""),
            "up": time.time() - p.create_time(), "cpu": cpu,
            "mb": p.memory_info().rss // 2**20,
            "target": Path(out).parent.parent.name if out else "?",
        }
    except psutil.Error:
        return None


def _alive(p) -> bool:
    try:
        return p.is_running()
    except Exception:  # psutil.Error, or psutil absent
        return False


def prune_primed(primed: dict) -> None:
    """Drops the processes that have exited. Every rustc ever seen leaves its psutil.Process
    in `primed`, and on Windows each one holds an open process handle: unpruned, a day of
    builds left ~1700 handles open in one watcher (measured 2026-10-17)."""
    for pid in [pid for pid, p in primed.items() if not _alive(p)]:
        del primed[pid]


def rustc_line(info: dict, indent: str, with_target: bool = False) -> str:
    cpu = "   …" if info["cpu"] is None else f"{info['cpu']:4.1f}%"
    target = f"  {CYAN}{info['target']}{RESET}" if with_target else ""
    return (f"{indent}{info['crate']:<32} {fmt_age(info['up']):>5}  "
            f"{cpu} {DIM}cpu{RESET}  {info['mb']:>5} {DIM}MB{RESET}{target}")


def job_tree(pid, primed: dict) -> tuple[list[dict], set[int]]:
    """The rustc this job spawned (longest-running first), and every pid in its tree."""
    if psutil is None:
        return [], set()
    try:
        kids = psutil.Process(int(pid)).children(recursive=True)
    except (psutil.Error, ValueError, TypeError):
        return [], set()
    infos = [i for i in (rustc_info(k, primed) for k in kids) if i]
    return sorted(infos, key=lambda i: -i["up"]), {k.pid for k in kids}


def stray_rustc(owned: set[int], primed: dict) -> list[dict]:
    if psutil is None:
        return []
    out = []
    for p in psutil.process_iter(["name"]):
        if p.pid in owned or (p.info["name"] or "").lower() not in COMPILERS:
            continue
        info = rustc_info(p, primed)
        if info:
            out.append(info)
    return out


# ------------------------------------------------------------------ frame

# Terminals at least this wide get two columns: the running groups left, the rest right.
WIDE_COLS = 160
# Queue rows shown; the rest is a count, so a tall queue never pushes the slots off the screen.
QUEUE_ROWS = 10
# Cells in a job's progress bar, and the narrowest the right column may get when wide.
BAR_W = 16
SIDE_MIN = 60


def pad(s: str, width: int) -> str:
    """`s` padded with spaces to `width` visible columns (never cut)."""
    return s + " " * max(0, width - visible_len(s))


def job_worktree(rec: dict) -> str:
    """The worktree a job works on. A `vitest --root <path>` job runs from the repo root, so
    its cwd names the wrong checkout: the `--root` argument wins."""
    args = [str(a) for a in rec.get("argv") or []]
    for i, a in enumerate(args):
        if a == "--root" and i + 1 < len(args):
            return short_wt(args[i + 1])
        if a.startswith("--root="):
            return short_wt(a[len("--root="):])
    return short_wt(rec.get("worktree"))


def job_kind(rec: dict) -> str:
    """A short name for what the job runs: `nextest nucleos-core`, `vitest`, `npm test`, ..."""
    args = [str(a) for a in rec.get("argv") or []]
    if not args:
        return "?"
    stem = Path(args[0]).stem.lower()
    rest = args[1:]
    if stem.startswith("cargo"):
        sub = next((a for a in rest if not a.startswith(("-", "+"))), "")
        pkgs = []
        for i, a in enumerate(rest):
            if a in ("-p", "--package") and i + 1 < len(rest):
                pkgs.append(rest[i + 1])
            elif a.startswith("--package="):
                pkgs.append(a.split("=", 1)[1])
        name = {"test": "cargo test", "t": "cargo test", "": "cargo"}.get(sub, sub)
        if "--workspace" in rest:
            pkgs = ["workspace"]
        extra = (pkgs[0] if len(pkgs) == 1 else f"{len(pkgs)} crates") if pkgs else ""
        return f"{name} {extra}".strip()
    if "vitest" in rest or stem == "vitest":
        return "vitest"
    first = next((a for a in rest if not a.startswith("-")), "")
    if stem in ("npm", "pnpm", "yarn", "npx"):
        if stem != "npx" and first in ("test", "t"):
            return f"{stem} test"
        return f"{stem} {first}".strip()
    return f"{stem} {Path(first).name}".strip() if first else stem


def gate_arg(rec: dict) -> str | None:
    """The gate a worktree lock's holder runs, by its gates.sh argument (`all`, `core`, ...),
    `gate` for a holding run that is not gates.sh; None for a lock that is no gate (a lone
    broker job holds its own tree)."""
    args = [str(a) for a in rec.get("argv") or []]
    for i, a in enumerate(args):
        if Path(a).name == "gates.sh":
            return args[i + 1] if i + 1 < len(args) else "gate"
    return "gate" if rec.get("hold") else None


def fmt_short(s: float) -> str:
    """A duration in at most two units and no seconds past a minute: `42s`, `31m`, `1h51`."""
    s = int(s)
    if s < 60:
        return f"{s}s"
    if s < 3600:
        return f"{s // 60}m"
    return f"{s // 3600}h{s % 3600 // 60:02d}"


def tbar(done: float, total: float, width: int = 12) -> str:
    """A bracketless bar and its percentage, for a table cell."""
    frac = min(1.0, done / total) if total else 0.0
    filled = int(frac * width)
    return f"{CYAN}{'█' * filled}{RESET}{DIM}{'░' * (width - filled)}{RESET} {int(frac * 100):>3}%"


def usual_s(rec: dict) -> float | None:
    """Median wall time of earlier runs of the same argv, None when it never ran."""
    runs, _ = _past_runs(rec, "run_s")
    vals = [float(r["run_s"]) for r in runs]
    return statistics.median(vals) if vals else None


def cpu_compact(rec: dict, used: float | None, field: str) -> str:
    """CPU used so far against the median of earlier runs (`cpu_s` for a whole run,
    `prep_cpu_s` for what precedes the build), as a short meter. CPU rather than the wall
    clock: a starved job stops advancing instead of running ahead. An estimate."""
    if used is None:
        return ""
    runs, _ = _past_runs(rec, field)
    vals = [float(r[field]) for r in runs]
    if len(vals) < 2:
        return f"{DIM}{fmt_short(used)} cpu{RESET}"
    usual = statistics.median(vals)
    if used > usual:
        return f"{DIM}{fmt_short(used)} cpu, over usual{RESET}"
    return f"{tbar(min(used, usual * 0.99), usual, BAR_W)} {DIM}cpu est{RESET}"


PHASE_ORDER = ("prepare", "compile", "test", "run")


def job_cells(f: Path, r: dict, primed: dict, owned: set[int]) -> tuple[dict, list]:
    """The table cells of a running job (`job`, `phase_name`, `progress`, `time`, `notes`) and its
    optional dim detail lines as (rank, text), which `fit` drops first, lowest rank last."""
    phases = phases_of(r.get("argv") or [])
    prog = read_progress(r.get("pid"))
    now = current_phase(phases, prog)
    failed = 0
    details: list[tuple[int, str]] = []
    if now == "compile":
        done, total = prog.get("units_done") or 0, prog.get("units_total") or 0
        prog_txt = f"{tbar(done, total, BAR_W)}  {DIM}{done}/{total}{RESET}"
    elif now == "test":
        total, done = prog.get("tests_total"), prog.get("tests_done") or 0
        failed = prog.get("failed") or 0
        if total:
            # A test that re-runs its own binary adds its child's `test ... ok` line.
            done = min(done, total)
            prog_txt = f"{tbar(done, total, BAR_W)}  {DIM}{done}/{total}{RESET}"
        else:
            prog_txt = f"{DIM}starting…{RESET}"
        # The name of the latest finished test is not shown: the owner finds it noise.
    else:
        prog_txt = cpu_compact(r, prog.get("cpu_s"), "cpu_s" if now == "run" else "prep_cpu_s")
        if prog.get("step"):
            details.append((2, f"step: {prog['step']}"))
    ff = failed_last_time(heavy.state_dir(), r)
    if ff:
        details.append((1, f"failed last time: {ff}"))
    usual = usual_s(r)
    notes = []
    frozen = frozen_for(r, time.time())
    if frozen is not None:
        notes.append(f"{RED if frozen >= 60 else YELLOW}FROZEN"
                     f"{' ' + fmt_age(frozen) if frozen else ''}{RESET}")
    if failed:
        notes.append(f"{RED}{failed} failed{RESET}")
    if mem_compact(r):
        notes.append(mem_compact(r))
    prio = heavy._int_prio(r.get("prio"))
    if prio != 0:
        notes.append(f"{DIM}prio {prio}{RESET}")
    if int(r.get("weight") or 1) != 1:
        notes.append(f"{DIM}weight {r.get('weight')}{RESET}")
    if r.get("session"):
        title = session_title(str(r["session"])) or "untitled"
        notes.append(f"{DIM}{title[:24]}{RESET}")
    # Elapsed against the usual wall time of the same command.
    took = fmt_short(age_s(f, r)) + (f" {DIM}/ ~{fmt_short(usual)}{RESET}" if usual else "")
    infos, tree = job_tree(r.get("pid"), primed)
    owned |= tree
    details += [(i, rustc_line(info, "rustc ")) for i, info in enumerate(infos)]
    cells = {"job": job_kind(r), "phase_name": now, "progress": prog_txt, "time": took,
             "notes": f" {DIM}·{RESET} ".join(notes), "_rustc": infos}
    return cells, sorted(details, key=lambda d: d[0])


def admission_words(dyn: dict | None, used: int, cap: int) -> str:
    """The admission state in plain words, from the same data the broker decides on."""
    if dyn is not None:
        if dyn["short"]:
            return f"{YELLOW}holding: {', '.join(dyn['short'])}{RESET}"
        return f"{GREEN}admitting{RESET}"
    return f"{YELLOW}full{RESET}" if used >= cap else f"{GREEN}admitting{RESET}"


def build(primed: dict, cols: int = 10**6) -> dict:
    """The frame's parts: `header`, `footer`, `alerts`, `running` (lines of the left column)
    and `side` (queue, slots, health, orphans, stray rustc)."""
    d = heavy.state_dir()
    held = heavy._entries(d / "held", reap=False)
    used = sum(int(r.get("weight") or 1) for _, r in held)
    cap = heavy.capacity()
    now = time.time()
    locks = worktree_locks(d)
    alerts: list[str] = []
    tags: list[str] = []  # item ids the lines point at: `[<n>z` is tags[n-1], see `mark_lines`

    def tg(kind: str, item_id: str) -> str:
        tags.append(item_id)
        return f"[{len(tags)}{kind}"
    dyn = dynamic_state(held)
    # The dynamic ceiling comes from the same probe the state was read with.
    dcap = dyn["cap"] if dyn is not None else cap
    # Dynamic admission counts jobs, not weight: show what it counts.
    header = (f"{BOLD}heavy broker{RESET}  {time.strftime('%H:%M:%S')}   "
              + (f"jobs {bar(len(held), dcap)}" if dyn is not None else f"capacity {bar(used, cap)}"))
    if psutil is not None:
        vm = psutil.virtual_memory()
        colour = RED if vm.available < 2 * 2**30 else (YELLOW if vm.available < 4 * 2**30 else GREEN)
        header += (f"   RAM {colour}{vm.available / 2**30:.1f} GB free{RESET}"
                   f"{DIM} of {vm.total / 2**30:.0f}{RESET}")
        if vm.available < 2 * 2**30:
            alerts.append(f"{RED}RAM {vm.available / 2**30:.1f} GB free: builds swap, "
                          f"cpu/wall drops{RESET}")
    if dyn is not None and dyn["idle"] is not None:
        header += f"{DIM}   idle {dyn['idle']:.1f} cores{RESET}"
    header += "   " + admission_words(dyn, used, dcap)
    header += disk_header(d, now)
    for _, r in held:
        fz = frozen_for(r, now)
        if fz is not None:
            alerts.append(f"{RED}{tag(r.get('pid'))} frozen for {fmt_age(fz)} "
                          f"(RAM below floor){RESET}")

    slots: dict[int, dict] = {}
    try:
        for k in range(1, heavy.target_slots() + 1):
            slots[k] = heavy._read_slot(d, k)
    except Exception:  # a view must not die on one unreadable file
        pass
    # A slot names its holder by the broker's pid, the same pid as the held record.
    held = sorted(held, key=lambda fr: -age_s(*fr))
    held_pids = {r.get("pid") for _, r in held}
    slot_of = {rec.get("pid"): k for k, rec in slots.items() if heavy._slot_busy(rec)}
    queue = heavy._queue_order(heavy._entries(d / "queue", reap=False), d)
    rows = history()
    live_locks = [l for l in locks if l["alive"]]

    # RUNNING, grouped by phase: a heading per phase (pipeline order, "between jobs" last), a
    # row per job. Every row names its own worktree and that worktree's live lock (usually a
    # gate); the lock's notes sit on the first row of the worktree.
    lock_of = {job_worktree(lock["rec"]): lock for lock in live_locks}
    wts = list(lock_of) + [wt for wt in dict.fromkeys(job_worktree(r) for _, r in held)
                           if wt not in lock_of]
    name_w = min(30 if cols >= WIDE_COLS else 20, max((len(wt) for wt in wts), default=0))
    short = {wt: wt if len(wt) <= name_w else wt[:name_w - 1] + "…" for wt in wts}
    gate_of: dict[str, str] = {}
    notes_of: dict[str, list[str]] = {}
    for wt in wts:
        lock = lock_of.get(wt)
        gate_of[wt] = f"{DIM}·{RESET}"
        notes_of[wt] = []
        if lock is None:
            continue
        rec = lock["rec"]
        gate_of[wt] = f"{gate_arg(rec) or 'gate'} {DIM}{fmt_short(lock['age'])}{RESET}"
        lprio = heavy._int_prio(rec.get("prio"))
        if lprio != 0:
            notes_of[wt].append(f"prio {lprio}")
        if is_warm(rec):
            notes_of[wt].append(f"{YELLOW}WARM{RESET}")
        lefts = []
        for prio, wage, wrec in lock["waiters"]:
            left = exit75_in(wage, waiter_cap(wrec))
            if left is not None:
                lefts.append(left)
                alerts.append(f"{RED}waiter on {wt} (prio {prio}) waited {fmt_age(wage)}: "
                              f"exit 75 in ~{fmt_age(left)}{RESET}")
        if lefts:
            notes_of[wt].append(f"{RED}{len(lock['waiters'])} waiting, "
                                f"exit 75 in ~{fmt_age(min(lefts))}{RESET}")
        elif lock["waiters"]:
            notes_of[wt].append(f"{YELLOW}{len(lock['waiters'])} waiting{RESET}")
    owned: set[int] = set()
    by_phase: dict[str, list[dict]] = {}
    cells_of: dict = {}
    for f, r in held:
        cells, details = job_cells(f, r, primed, owned)
        cells_of[r.get("pid")] = (cells, cells.pop("_rustc", []))
        wt = job_worktree(r)
        by_phase.setdefault(cells["phase_name"], []).append(
            {"wt": wt, "job": cells["job"], "progress": cells["progress"], "time": cells["time"],
             "own": cells["notes"], "details": details, "id": broker_view.run_id(r)})
    busy = {t["wt"] for rows_ in by_phase.values() for t in rows_}
    idle = [{"wt": wt, "job": f"{DIM}·{RESET}", "progress": "",
             "time": fmt_short(lock_of[wt]["age"]), "own": "", "details": [],
             "id": broker_view.lock_id(lock_of[wt]["rec"])}
            for wt in lock_of if wt not in busy]
    order = [p for p in PHASE_ORDER if p in by_phase]
    order += [p for p in by_phase if p not in PHASE_ORDER]
    sections = [(p.upper(), by_phase[p]) for p in order]
    if idle:
        sections.append(("BETWEEN JOBS", idle))
    # Cells are collected first so every column is as wide as its widest cell, across phases.
    seen: set[str] = set()
    for _, rows_ in sections:
        for t in rows_:
            wt = t["wt"]
            first = wt not in seen
            seen.add(wt)
            notes = (notes_of[wt] if first else []) + ([t["own"]] if t["own"] else [])
            t["notes"] = f" {DIM}·{RESET} ".join(notes)
            t["wt"], t["gate"] = short[wt], gate_of[wt]
    table = [t for _, rows_ in sections for t in rows_]
    titles = ["WORKTREE", "GATE", "JOB", "PROGRESS", "TIME"]
    running = [f"{BOLD}RUNNING ({len(held)}){RESET}"]
    if table:
        keys = ["wt", "gate", "job", "progress", "time"]
        w = {k: max((visible_len(t[k]) for t in table), default=0) for k in keys}
        for k, title in zip(keys, titles):
            w[k] = max(w[k], len(title))
        running.append(" " + DIM + "  ".join(pad(t, w[k]) for k, t in zip(keys, titles))
                       + "  NOTES" + RESET)
        job_col = 1 + w["wt"] + 2 + w["gate"] + 2
        for head, rows_ in sections:
            running.append(f"{YELLOW}{BOLD}{head} ({len(rows_)}){RESET}")
            for t in rows_:
                base = (tg("z", t["id"]) + " " + pad(t["wt"], w["wt"]) + "  " + pad(t["gate"], w["gate"]) + "  "
                        + pad(t["job"], w["job"]) + "  " + pad(t["progress"], w["progress"])
                        + "  " + pad(t["time"], w["time"]))
                line = base + "  " + t["notes"]
                if cols < WIDE_COLS and t["notes"] and visible_len(line) > cols:
                    # Too wide for the screen: the notes (FROZEN, "N failed") go on their own
                    # line under the row rather than being clipped.
                    running.append(base.rstrip())
                    running.append(" " * job_col + t["notes"])
                else:
                    running.append(line.rstrip())
                for rank, text in t["details"]:
                    running.append(f"{RUSTC_MARK}{rank}{RUSTC_MARK}" + " " * job_col
                                   + f"{DIM}{text}{RESET}")
    else:
        running.append(f"  {DIM}(nothing){RESET}")

    side: list[str] = []
    side.append(f"{BOLD}QUEUED ({len(queue)}){RESET}" + ("" if queue else f"  {DIM}empty{RESET}"))
    reasons: dict[int, str] = {}
    for i, (f, r) in enumerate(queue, 1):
        reason = queue_reason(i, r, used, dcap, dyn)
        if r.get("wait_why"):
            reason += f" [{', '.join(str(w) for w in r['wait_why'])}]"
        reasons[i] = reason
        if i > QUEUE_ROWS:
            continue
        n_retry = retries(r, rows, now)
        prio = heavy._int_prio(r.get("prio"))
        side.append(f"{tg('z', broker_view.queue_id(f, r)) if i <= QUEUE_ROWS else ''}  {i}. {job_worktree(r)[:18]:<18} {job_kind(r)[:16]:<16} "
                    f"{fmt_short(age_s(f, r)):>5}  {DIM}{reason}{RESET}"
                    + (f"  prio {prio}" if prio != 0 else "")
                    + (f"  {RED}{n_retry} retries/1h{RESET}" if n_retry else ""))
    if len(queue) > QUEUE_ROWS:
        side.append(f"  {DIM}… {len(queue) - QUEUE_ROWS} more{RESET}")
    denied = denial_counts(d, now)
    if denied:
        side.append(f"  {DIM}denied 1h: "
                    + " · ".join(f"{tg('y', broker_view.denial_id(w))}{w} {n}[0x" for w, n in denied[:5])
                    + RESET)
    side.append("")

    recent = recent_runs(d)
    if recent:
        side.append(f"{BOLD}RECENT{RESET}")
        marks = []
        for r in reversed(recent):
            code = r.get("exit")
            marks.append((r, f"{GREEN}✓{RESET}" if code == 0 else
                          f"{RED}✗ {EXIT_WORDS.get(code, f'exit {code}')}{RESET}"))
        mark_w = max(visible_len(m) for _, m in marks)
        for k, (r, mark) in enumerate(marks):
            end = ts_epoch(r.get("end"))
            dur = _num(r.get("run_s"))
            ago = fmt_short(max(0, now - end)) if end else ""
            side.append(f"{tg('z', broker_view.log_id(r, k))}  {pad(mark, mark_w)} {DIM}{ago:>4}{RESET}  {job_worktree(r)[:20]:<20} "
                        f"{job_kind(r)[:20]:<20} {fmt_age(dur) if dur is not None else '-':>6}")
        side.append("")

    parts = []
    lock_wt = {l["rec"].get("pid"): job_worktree(l["rec"]) for l in live_locks}
    for k, rec in slots.items():
        if heavy._slot_busy(rec):
            name = short_wt(rec.get("worktree"))
            if name == "-":
                # A slot pinned by a hold-worktree session may record no worktree: the session
                # is the gate holding a worktree lock, so name that worktree.
                name = lock_wt.get(rec.get("session"), "busy")
            who = f"{colour_of(rec.get('pid'))}{name}{RESET}"
            if rec.get("pid") not in held_pids:
                who += (f" {DIM}(pinned between jobs){RESET}" if heavy._session_alive(rec)
                        else f" {DIM}(not in broker){RESET}")
            parts.append(f"pool-{k} {who}")
        else:
            parts.append(f"{DIM}pool-{k} free{RESET}")
    side.append(f"{BOLD}SLOTS{RESET}  " + f" {DIM}·{RESET} ".join(parts))

    h = health(rows, read_mutex_tail(d), now)
    med = h["wait_token_med"]
    dot = f" {DIM}·{RESET} "
    side.append(f"{BOLD}HEALTH 3h{RESET}  runs {h['runs']}{dot}exit75 {h['exit75']}{dot}"
                f"exit101 {h['exit101']}{dot}wait med {'-' if med is None else f'{med:.0f}s'}{dot}"
                f"mutex slow {h['mutex_slow']}/timeout {h['mutex_timeout']}")
    if h["mutex_timeout"]:
        alerts.append(f"{RED}broker mutex timed out {h['mutex_timeout']}x in the last 3h{RESET}")

    # A warm job (held, or holding a worktree lock) while a prio-0 job waits: the warm one
    # is what the wait is for.
    prio0 = [age_s(f, r) for f, r in queue if heavy._int_prio(r.get("prio")) == 0]
    prio0 += [wage for l in live_locks for p, wage, _ in l["waiters"] if p == 0]
    if prio0:
        warm = {r.get("pid"): r for _, r in held if is_warm(r)}
        warm.update({l["rec"].get("pid"): l["rec"] for l in live_locks if is_warm(l["rec"])})
        for pid, r in warm.items():
            alerts.append(f"{YELLOW}WARM{RESET} {tag(pid)} {YELLOW}holds weight "
                          f"{int(r.get('weight') or 1)} while a prio-0 job waits "
                          f"{fmt_age(max(prio0))}{RESET}")

    stale = [l["rec"] for l in locks if not l["alive"]]
    if stale:
        side.append("")
        side.append(f"{BOLD}ORPHAN LOCKS ({len(stale)}){RESET} "
                    f"{DIM}dead pid, taken over next call{RESET}")
        for r in stale:
            side.append(f"{tg('z', broker_view.orphan_id(r))}  {RED}✗{RESET} {job_worktree(r):<28} {DIM}{short_argv(r)}{RESET}")

    strays = stray_rustc(owned, primed)
    if strays:
        side.append("")
        side.append(f"{BOLD}RUSTC OUTSIDE THE BROKER ({len(strays)}){RESET} "
                    f"{DIM}cargo started without heavy.py{RESET}")
        side.extend(tg("z", broker_view.stray_id(i)) + rustc_line(i, "  ", with_target=True)
                    for i in strays)

    footer = f"{DIM}Ctrl+C to quit  ·  GATE: agents on that tree fail fast  ·  {d}{RESET}"
    if psutil is None:
        footer += f"  {DIM}(pip install psutil to see rustc and RAM){RESET}"
    alert_lines = ([f"{BOLD}ALERTS{RESET}"] + [f"  {a}" for a in alerts]) if alerts else []
    try:
        items = broker_view.make_items({
            "d": d, "now": now, "cols": cols, "held": held, "queue": queue[:QUEUE_ROWS], "cells": cells_of,
            "reasons": reasons, "rows": rows, "recent": recent, "denials": denial_counts(d, now)[:5],
            "denial_rows": read_jsonl_tail(d, "denials.jsonl", 65536), "stale": stale, "strays": strays,
            "idle": [lock_of[wt] for wt in lock_of if wt not in busy]})
    except Exception as exc:  # the list must not take the overview down with it
        items = []
        alert_lines += [f"  {RED}item list failed: {type(exc).__name__}: {exc}{RESET}"]
    return {"header": header, "footer": footer, "alerts": alert_lines,
            "running": running, "side": side, "items": items, "tags": tags}


def frame(primed: dict, cols: int = 120, rows: int | None = None, keep: dict | None = None,
          sel: str | None = None) -> str:
    """The screen as text. Narrow (`cols` < WIDE_COLS): one column, alerts first. Wide: running
    groups left, alerts/queue/slots/health right, each column fitted to `rows` on its own.
    With `rows` None a narrow frame is returned unfitted, detail lines still marked for `fit`.
    `sel` is the selected item id: a cut never hides its row."""
    s = build(primed, cols)
    if keep is not None:
        keep["build"] = s  # the parts the navigable screen is made of
    return layout(s, cols, rows, sel)


def layout(s: dict, cols: int, rows: int | None = None, sel: str | None = None) -> str:
    """`frame`'s cheap half: lay the parts `build` returned out for a size. Pure formatting, so
    the key loop redraws from cached parts at the current size and selection."""
    want = _wants(s.get("tags") or [], sel)
    if cols < WIDE_COLS:
        lines = [s["header"], ""] + s["alerts"] + [""] + s["running"] + [""] + s["side"] + ["", s["footer"]]
        text = "\n".join(lines)
        return text if rows is None else "\n".join(fit(text, rows, want))
    room = 10**6 if rows is None else max(3, rows - 3)
    left = fit("\n".join(s["running"]), room, want)
    right = fit("\n".join(s["alerts"] + ([""] if s["alerts"] else []) + s["side"]), room, want)
    # The left column is as wide as its widest line (so the right one sits right beside it,
    # never across a gap), short of what leaves the right column SIDE_MIN.
    need = max((visible_len(l) for l in left), default=0)
    lw = max(40, min(need, cols - 3 - SIDE_MIN))
    rw = cols - lw - 3
    sep = f" {DIM}│{RESET} "
    body = []
    for i in range(max(len(left), len(right))):
        a = clip(left[i], lw) if i < len(left) else ""
        b = clip(right[i], rw) if i < len(right) else ""
        body.append(pad(a, lw) + sep + b)
    return "\n".join([s["header"], ""] + body + [s["footer"]])


_TAG = re.compile(r"\[(\d+)[zy]")


def _wants(tags: list[str], sel: str | None):
    """A predicate on a screen line: does it carry the selected item's row?"""
    if sel is None or not tags:
        return None

    def want(line: str) -> bool:
        return any(0 < int(m.group(1)) <= len(tags) and tags[int(m.group(1)) - 1] == sel
                   for m in _TAG.finditer(line))
    return want


def fit(text: str, rows: int, want=None) -> list[str]:
    """The text cut to the given height, so it never scrolls: drop the detail lines (rustc,
    last finished test) of each job from the last rank up, then cut the tail and say how
    much was left out. Marked lines are returned without their mark. `want(line)` picks the
    selected row: when the cut would hide it the window moves down to show it."""
    lines = text.split("\n")

    def keep(limit: int) -> list[str]:
        out = []
        for line in lines:
            if line.startswith(RUSTC_MARK):
                rank, _, rest = line[1:].partition(RUSTC_MARK)
                if int(rank) < limit:
                    out.append(rest)
            else:
                out.append(line)
        return out

    for limit in (4, 2, 1, 0):
        out = keep(limit)
        if len(out) <= rows:
            break
    hidden = sum(1 for line in lines if line.startswith(RUSTC_MARK)) - sum(
        1 for line in lines if line.startswith(RUSTC_MARK)
        and int(line[1:].partition(RUSTC_MARK)[0]) < limit)
    if hidden:
        out[-1] += f"   {DIM}(+{hidden} detail lines not shown){RESET}"
    if len(out) > rows:
        cut = len(out) - rows + 1
        at = next((i for i, line in enumerate(out) if want and want(line)), None)
        start = 0
        if at is not None and at >= rows - 1:
            start = min(at - (rows - 2), len(out) - (rows - 1))  # the selected row is the last shown
        out = out[start:start + rows - 1] + [f"{YELLOW}… {cut} more lines: enlarge the terminal{RESET}"]
    return out


def render(primed: dict, cols: int, rows: int, keep: dict | None = None, sel: str | None = None) -> list[str]:
    """One screenful: the frame cut to `rows` and every line clipped to `cols`. A frame that
    raises becomes a red footer on the last row instead of ending the view."""
    try:
        text, err = frame(primed, cols, rows, keep, sel), None
    except Exception as exc:  # a view must outlive one bad frame
        text, err = "", f"{RED}frame error: {type(exc).__name__}: {exc}{RESET}"
    out = text.split("\n") if text else []
    out = out[:rows - 1] + [err] if err else out[:rows]
    return [clip(line, cols) for line in out]


class Collector:
    """Gathers the costly data (the broker frame, held jobs) on a background thread, about every
    `interval` seconds, so the key loop only formats what is cached and never waits on it."""

    def __init__(self, interval: float):
        self.interval = max(0.2, interval)
        self.primed: dict = {}
        self.size = (120, 40)  # (cols, rows) the broker frame is built for
        self.broker: list[str] = []
        self.model: dict = {"header": "", "alerts": [], "items": [], "tags": []}  # the navigable broker screen
        self.jobs: list[dict] = []
        self.version = 0
        self.took = 0.0
        self._lock = threading.Lock()

    def collect(self) -> None:
        """One pass: the data is built outside the lock and swapped in whole."""
        t0 = time.perf_counter()
        cols, rows = self.size
        keep: dict = {}
        lines = render(self.primed, cols, rows - 2, keep)  # a tab bar above and a hint below
        built = keep.get("build")
        model = ({k: built[k] for k in ("header", "alerts", "items", "tags", "running", "side", "footer")}
                 if built else None)
        prune_primed(self.primed)
        try:
            jobs = held_jobs()
        except Exception:  # a bad record must not end the thread
            jobs = self.jobs
        with self._lock:
            self.broker, self.jobs, self.took = lines, jobs, time.perf_counter() - t0
            if model is not None:  # a frame that failed keeps the last good list
                self.model = model
            self.version += 1

    def get(self) -> tuple[list[str], list[dict], int]:
        with self._lock:
            return self.broker, self.jobs, self.version

    def get_model(self) -> dict:
        with self._lock:
            return self.model

    def start(self) -> None:
        def loop() -> None:
            while True:
                try:
                    self.collect()
                except Exception:
                    pass
                time.sleep(self.interval)
        threading.Thread(target=loop, daemon=True).start()


def relayout(model: dict, cols: int, rows: int, sel: str | None) -> list[str]:
    """The broker screen lines for a size and selection, from the parts the Collector cached."""
    try:
        return [clip(l, cols) for l in layout(model, cols, rows, sel).split("\n")[:rows]]
    except Exception:
        return []


def apply_keys(keys: list[str], screen: str, ui: dict, order: list[str], *, tree: dict | None = None,
               run=None) -> tuple[str, dict, bool]:
    """Fold every pending key into (screen, ui); the bool is True on `q`. Pure, so a test drives it
    with a queue of keys and sees one redraw's worth of result. `order` is the selectable ids of
    the current screen (trees or broker items), `tree` the overview entry of the open tree. While
    an answer is typed no letter is a command (q/t/b are text). A confirmed action is handed to
    `run(act) -> (ok, message)`; the message becomes the notice and an answered decision is marked
    done."""
    for key in keys:
        if screen == "trees" and tree_view.text_mode(ui):
            ui = tree_view.handle_key(ui, key, order, tree)
        elif key == "q":
            return screen, ui, True
        elif key in ("t", "b"):
            screen = "trees" if key == "t" else "broker"
            ui = {"screen": "list", "sel": ui["sel"]}
        elif screen == "trees":
            ui = tree_view.handle_key(ui, key, order, tree)
        else:
            ui = broker_view.handle_key(ui, key, order)
        act = ui.get("act")
        if act:
            ui = {k: v for k, v in ui.items() if k != "act"}
            ok, msg = run(act) if run else (False, "no daemon client")
            ui["notice"] = (f"{RED}{msg}{RESET}" if not ok else f"{GREEN}{msg}{RESET}")
            if ok:
                ui["done"] = sorted(set(ui.get("done") or ()) | {str(act["id"])})
    return screen, ui, False


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    ap.add_argument("--interval", type=float, default=2.0)
    args = ap.parse_args()
    os.system("")  # turns on ANSI escapes in a Windows console
    try:
        sys.stdout.reconfigure(encoding="utf-8", errors="replace")
    except (AttributeError, ValueError):
        pass
    tree_view.HW = sys.modules[__name__]
    poller = tree_view.Poller()
    poller.start()
    client = tree_view.Client()
    collector = Collector(args.interval)
    size = shutil.get_terminal_size((120, 40))
    collector.size = (size.columns, max(5, size.lines))
    collector.start()
    screen = "broker"
    ui = {"screen": "list", "sel": None}  # the trees screen: the list, or one tree in detail
    # Alternate screen (no scrollback to push frames into, as htop and less do), cursor
    # hidden, line wrap off so a long line costs one row; each frame is drawn over the last
    # from the top-left instead of clearing the screen, which is what made the VS Code
    # terminal grow a scrollback and stop following.
    sys.stdout.write("\x1b[?1049h\x1b[?25l\x1b[?7l")
    pending: list[str] = []
    try:
        with tree_view.Keys() as keys:
            while True:
                size = shutil.get_terminal_size((120, 40))
                rows = max(5, size.lines)
                collector.size = (size.columns, rows)
                broker, jobs, _ = collector.get()
                model = collector.get_model()
                snap = poller.snapshot()
                order = (tree_view.selectable_ids(snap, jobs) if screen == "trees"
                         else broker_view.item_ids(model))
                open_tree = next((t for t in snap.get("overview") or []
                                  if t.get("id") == ui.get("sel")), None) if ui.get("screen") == "detail" else None
                open_tree = tree_view.with_full_questions(open_tree, snap)
                screen, ui, quit_ = apply_keys(pending, screen, ui, order, tree=open_tree,
                                               run=lambda act: do_action(client, poller, act))
                pending = []
                keys.keep_case = screen == "trees" and tree_view.text_mode(ui)
                if quit_:
                    return 0
                if screen == "trees":
                    ui = tree_view.handle_key(ui, None, order, open_tree)  # keeps a selection that exists
                    poller.select(ui["sel"] if ui["screen"] == "detail" else None)
                    out = tree_view.render_trees(snap, size.columns, rows, jobs, ui=ui)
                else:
                    ui = broker_view.handle_key(ui, None, order)
                    if "running" in model:  # re-laid out at once for this size and selection
                        broker = relayout(model, size.columns, rows - 2, ui.get("sel")) or broker
                    out = broker_view.render_broker(model, broker, size.columns, rows, ui)
                sys.stdout.write("\x1b[H" + "\x1b[K\n".join(out) + "\x1b[K\x1b[J")
                sys.stdout.flush()
                # A key redraws at once; otherwise the frame is refreshed a few times a second
                # (cheap: it only formats cached data), well inside `--interval`.
                pending = keys.wait_keys(min(0.5, args.interval))
    except KeyboardInterrupt:
        return 0
    finally:
        sys.stdout.write("\x1b[?7h\x1b[?25h\x1b[?1049l")
        sys.stdout.flush()


def do_action(client, poller, act: dict) -> tuple[bool, str]:
    """Send a confirmed tree action to the daemon, then refresh the overview in the background
    (it is a slow query, so the screen shows the answered decision as done meanwhile)."""
    ok, msg = tree_view.perform(client, act)
    if ok:
        threading.Thread(target=poller.poll_overview, daemon=True).start()
    return ok, msg


def held_jobs() -> list[dict]:
    """The broker's held jobs in the compact form the trees screen matches to leaves: kind, phase,
    percent, elapsed, failures, plus the record's `agent`, `session` and worktree name."""
    jobs = []
    for f, r in heavy._entries(heavy.state_dir() / "held", reap=False):
        prog = read_progress(r.get("pid"))
        phase = current_phase(phases_of(r.get("argv") or []), prog)
        done, total = ((prog.get("units_done"), prog.get("units_total")) if phase == "compile"
                       else (prog.get("tests_done"), prog.get("tests_total")))
        pct = min(100, round(100 * (done or 0) / total)) if total and phase in ("compile", "test") else None
        jobs.append({"kind": job_kind(r), "phase": phase, "pct": pct, "elapsed": fmt_short(age_s(f, r)),
                     "failed": prog.get("failed") or 0, "agent": r.get("agent"),
                     "session": r.get("session"), "worktree": short_wt(r.get("worktree"))})
    return jobs


if __name__ == "__main__":
    raise SystemExit(main())
