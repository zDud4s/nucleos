"""The navigable BROKER screen of `scripts/heavy_watch.py`.

The broker's state becomes a flat list of items (`make_items`): running jobs by phase, queued
jobs, recent finished runs, admission denials, orphan locks and rustc outside the broker. The list
screen selects one (up/down, j/k, PgUp/PgDn, same `handle_key` shape as the trees screen), Enter
opens its detail (argv, worktree, phase, progress, times, pid, agent, failing tests, exit code, the
matching `log.jsonl` rows, the files it lives in), Esc goes back, `o` toggles the old overview.
The screen is read-only: the broker has no safe cancel (a queued request belongs to a live waiter
process that would re-enqueue or fail), so nothing here writes to its state.

Every drawing function is pure over the model the collector built, so tests feed it fake items.
"""

from __future__ import annotations

import json
import os
import time
from pathlib import Path

import tree_view

KEY_HINT = "↑↓ select · Enter detail · o overview · t trees · q quit"
DETAIL_HINT = "↑↓ scroll · Esc back · t trees · q quit"
LOG_ROWS = 5  # earlier log rows of the same command shown in a detail


def _hw():
    return tree_view._hw()


def _dim(text: str) -> str:
    hw = _hw()
    return f"{hw.DIM}{text}{hw.RESET}"


def kv(key: str, value, width: int = 11) -> str:
    return f"  {_dim(f'{key:<{width}}')} {value}"


def wrapped(key: str, text: str, cols: int, width: int = 11) -> list[str]:
    """`key  text`, the text wrapped under itself."""
    lines = tree_view.wrap(text, max(20, cols - width - 3))
    if not lines:
        return [kv(key, "-", width)]
    return [kv(key, lines[0].strip(), width)] + [" " * (width + 3) + l for l in lines[1:]]


def log_matches(rows: list[dict], rec: dict, limit: int = LOG_ROWS) -> list[dict]:
    """The last log rows of the same command (same logged argv, same worktree when it is known)."""
    try:
        want = _hw().heavy._log_argv([str(a) for a in (rec.get("argv") or [])])
    except Exception:
        want = None
    wt = os.path.normcase(os.path.normpath(str(rec.get("worktree")))) if rec.get("worktree") else None
    out = [r for r in rows if want and r.get("argv") == want
           and (wt is None or not r.get("worktree")
                or os.path.normcase(os.path.normpath(str(r["worktree"]))) == wt)]
    return out[-limit:]


def log_line(r: dict) -> str:
    hw = _hw()
    code = r.get("exit")
    mark = f"{hw.GREEN}ok{hw.RESET}" if code == 0 else f"{hw.RED}exit {code}{hw.RESET}"
    run = hw._num(r.get("run_s"))
    extra = []
    if r.get("tests_failed"):
        extra.append(f"{r['tests_failed']} failed")
    if r.get("preempted"):
        extra.append("preempted")
    return (f"  {_dim(str(r.get('ts') or '?')[:19])}  {mark}  "
            f"{hw.fmt_age(run) if run is not None else '-'}" + (f"  {', '.join(extra)}" if extra else ""))


def failfirst_ids(d: Path, worktree, argv) -> list[str]:
    """Ids of the tests that failed last time for this worktree and command, from `failfirst/`."""
    hw = _hw()
    wt = os.path.normcase(os.path.normpath(str(worktree))) if worktree else None
    want = [str(a) for a in argv or []]
    try:
        files = list((Path(d) / "failfirst").glob("*.json"))
    except OSError:
        return []
    for f in files:
        try:
            r = json.loads(f.read_text(encoding="utf-8"))
        except (OSError, ValueError):
            continue
        if not isinstance(r, dict) or not isinstance(r.get("ids"), list):
            continue
        same_wt = wt is None or os.path.normcase(os.path.normpath(str(r.get("worktree")))) == wt
        ra = [str(a) for a in r.get("argv") or []]
        if same_wt and (ra == want or hw.heavy._log_argv(ra) == want):
            return [str(i) for i in r["ids"]]
    return []


def id_lines(ids: list[str], cols: int, title: str = "failing tests", limit: int = 30) -> list[str]:
    if not ids:
        return []
    hw = _hw()
    out = ["", f"{hw.RED}{title.upper()} ({len(ids)}){hw.RESET}"]
    out += [f"  {i}" for i in ids[:limit]]
    if len(ids) > limit:
        out.append(_dim(f"  +{len(ids) - limit} more"))
    return out


def common_lines(rec: dict, cols: int) -> list[str]:
    argv = " ".join(str(a) for a in rec.get("argv") or [])
    out = wrapped("argv", argv or "-", cols)
    out.append(kv("worktree", rec.get("worktree") or "-"))
    if rec.get("agent"):
        out.append(kv("agent", rec["agent"]))
    if rec.get("session"):
        title = _hw().session_title(str(rec["session"]))
        out.append(kv("session", f"{rec['session']}" + (f"  {_dim(title)}" if title else "")))
    return out


def detail_running(d: Path, f: Path, r: dict, prog: dict, cells: dict, infos: list[dict],
                   rows: list[dict], cols: int) -> list[str]:
    hw = _hw()
    pid = r.get("pid")
    out = [f"{hw.BOLD}{cells.get('job') or hw.job_kind(r)}{hw.RESET}  {hw.tag(pid)}  running"]
    out += common_lines(r, cols)
    gate = hw.gate_arg(r)
    out.append(kv("gate", gate or "-"))
    out.append(kv("pid", f"{pid}   weight {r.get('weight') or 1}   prio {hw.heavy._int_prio(r.get('prio'))}"))
    out.append(kv("phase", f"{cells.get('phase_name')}   {cells.get('progress') or ''}"))
    if cells.get("notes"):
        out.append(kv("notes", cells["notes"]))
    age = hw.age_s(f, r)
    usual = hw.usual_s(r)
    out.append(kv("elapsed", hw.fmt_age(age) + (f"   {_dim('usually ~' + hw.fmt_age(usual))}" if usual else "")))
    out.append(kv("queue wait", _dim("not kept on a held record; see the log rows below")))
    if prog:
        bits = [f"{k} {prog[k]}" for k in ("units_done", "units_total", "tests_done", "tests_total",
                                           "failed", "step") if prog.get(k) not in (None, "", 0)]
        if bits:
            out.append(kv("progress", ", ".join(bits)))
    out.append(kv("files", f"{f}"))
    out.append(kv("", f"{d / 'progress' / str(pid)}"))
    out.append(kv("output", _dim("goes to the caller's terminal; the broker keeps no output file")))
    ids = failfirst_ids(d, r.get("worktree"), r.get("argv"))
    out += id_lines(ids, cols, "failed last time")
    if infos:
        out += ["", f"{hw.BOLD}RUSTC{hw.RESET}"] + [hw.rustc_line(i, "  ") for i in infos[:8]]
    out += past_lines(rows, r)
    return out


def past_lines(rows: list[dict], rec: dict) -> list[str]:
    past = log_matches(rows, rec)
    if not past:
        return []
    return ["", f"{_hw().BOLD}EARLIER RUNS (log.jsonl){_hw().RESET}"] + [log_line(r) for r in reversed(past)]


def detail_queued(d: Path, pos: int, f: Path, r: dict, reason: str, rows: list[dict], cols: int) -> list[str]:
    hw = _hw()
    out = [f"{hw.BOLD}{hw.job_kind(r)}{hw.RESET}  {hw.tag(r.get('pid'))}  queued #{pos}"]
    out += common_lines(r, cols)
    out.append(kv("pid", f"{r.get('pid')}   weight {r.get('weight') or 1}   prio {hw.heavy._int_prio(r.get('prio'))}"))
    out.append(kv("waiting", hw.fmt_age(hw.age_s(f, r))))
    out.append(kv("why", reason))
    adm = r.get("adm")
    if isinstance(adm, dict) and adm:
        out.append(kv("admission", json.dumps(adm, default=str)[:300]))
    out.append(kv("file", str(f)))
    out += past_lines(rows, r)
    return out


def detail_recent(d: Path, r: dict, rows: list[dict], cols: int) -> list[str]:
    hw = _hw()
    code = r.get("exit")
    mark = f"{hw.GREEN}ok{hw.RESET}" if code == 0 else f"{hw.RED}{hw.EXIT_WORDS.get(code, f'exit {code}')}{hw.RESET}"
    out = [f"{hw.BOLD}{hw.job_kind(r)}{hw.RESET}  finished  {mark}"]
    out += common_lines(r, cols)
    out.append(kv("exit code", code))
    out.append(kv("started", r.get("ts") or "-"))
    out.append(kv("ended", r.get("end") or "-"))
    run = hw._num(r.get("run_s"))
    out.append(kv("run", hw.fmt_age(run) if run is not None else "-"))
    waits = [f"{k[:-2].replace('_', ' ')} {r[k]}s" for k in sorted(r) if k.startswith("wait_") and k.endswith("_s")
             and isinstance(r.get(k), (int, float))]
    out.append(kv("queue wait", ", ".join(waits) or "-"))
    tests = [f"{k.replace('tests_', '')} {r[k]}" for k in ("tests_total", "tests_done", "tests_failed", "tests_flaky")
             if r.get(k) is not None]
    if tests:
        out.append(kv("tests", ", ".join(tests)))
    out.append(kv("log", str(d / "log.jsonl")))
    ids = failfirst_ids(d, r.get("worktree"), r.get("argv")) if code not in (0, None) else []
    out += id_lines(ids, cols)
    out += ["", f"{hw.BOLD}LOG ROW{hw.RESET}"]
    out += tree_view.wrap(json.dumps(r, default=str), cols, "  ")
    return out


def detail_denial(d: Path, why: str, n: int, rows: list[dict], cols: int) -> list[str]:
    hw = _hw()
    out = [f"{hw.BOLD}admission denied: {why}{hw.RESET}", kv("last hour", f"{n} times"), kv("file", str(d / "denials.jsonl"))]
    shown = [r for r in rows if why in ((r.get("adm") or {}).get("why") or [])][-8:]
    if shown:
        out += ["", f"{hw.BOLD}LATEST ROWS{hw.RESET}"]
        for r in reversed(shown):
            out += tree_view.wrap(json.dumps(r, default=str), cols, "  ", 3)
    return out


def detail_lock(rec: dict, cols: int, why: str) -> list[str]:
    hw = _hw()
    out = [f"{hw.BOLD}{why}{hw.RESET}"] + common_lines(rec, cols)
    out.append(kv("pid", rec.get("pid")))
    return out


def detail_stray(info: dict, cols: int) -> list[str]:
    hw = _hw()
    return [f"{hw.BOLD}rustc outside the broker{hw.RESET}", kv("crate", info.get("crate")),
            kv("target", info.get("target")), kv("up", hw.fmt_age(info.get("up") or 0)),
            kv("memory", f"{info.get('mb')} MB"), "", _dim("cargo was started without heavy.py")]


# ------------------------------------------------------------------ model

def make_items(ctx: dict) -> list[dict]:
    """Every selectable thing of the broker as {id, section, row, detail}. `ctx` is what
    `heavy_watch.build` already holds: d, now, held, queue, cells (by pid: (cells, rustc infos)),
    reasons (queue reason by position), rows (log history), recent, denials, stale, strays, idle."""
    hw = _hw()
    d, cols = ctx["d"], ctx.get("cols", 120)
    items: list[dict] = []
    cells_of = ctx["cells"]
    order = [p for p in hw.PHASE_ORDER] + sorted({c[0]["phase_name"] for c in cells_of.values()} - set(hw.PHASE_ORDER))
    for phase in order:
        for f, r in ctx["held"]:
            cells, infos = cells_of.get(r.get("pid"), ({}, []))
            if cells.get("phase_name") != phase:
                continue
            row = (f"{hw.tag(r.get('pid'))} {hw.pad(hw.job_worktree(r)[:22], 22)} {hw.pad(cells['job'], 14)} "
                   f"{phase:<8} {cells['progress']}  {cells['time']}"
                   + (f"  {cells['notes']}" if cells.get("notes") else ""))
            items.append({"id": f"run:{r.get('pid')}", "section": f"RUNNING ({len(ctx['held'])})", "row": row,
                          "detail": detail_running(d, f, r, hw.read_progress(r.get("pid")), cells, infos,
                                                   ctx["rows"], cols)})
    for lock in ctx.get("idle", []):
        rec = lock["rec"]
        wt = hw.job_worktree(rec)
        items.append({"id": f"lock:{rec.get('pid')}:{wt}", "section": f"RUNNING ({len(ctx['held'])})",
                      "row": f"{hw.tag(rec.get('pid'))} {hw.pad(wt[:22], 22)} {_dim('between jobs ' + hw.fmt_short(lock['age']))}",
                      "detail": detail_lock(rec, cols, "worktree lock between jobs")})
    for i, (f, r) in enumerate(ctx["queue"], 1):
        reason = ctx["reasons"].get(i, "")
        row = (f"{i:>2}. {hw.pad(hw.job_worktree(r)[:22], 22)} {hw.pad(hw.job_kind(r)[:14], 14)} "
               f"{hw.fmt_short(hw.age_s(f, r)):>5}  {_dim(reason)}")
        items.append({"id": f"queue:{r.get('pid')}:{f.name}", "section": f"QUEUED ({len(ctx['queue'])})",
                      "row": row, "detail": detail_queued(d, i, f, r, reason, ctx["rows"], cols)})
    now = ctx["now"]
    for k, r in enumerate(reversed(ctx["recent"])):
        code = r.get("exit")
        mark = f"{hw.GREEN}✓{hw.RESET}" if code == 0 else f"{hw.RED}✗ {hw.EXIT_WORDS.get(code, f'exit {code}')}{hw.RESET}"
        end = hw.ts_epoch(r.get("end"))
        dur = hw._num(r.get("run_s"))
        row = (f"{hw.pad(mark, 12)} {_dim(hw.fmt_short(max(0, now - end)) if end else ''):>4} "
               f"{hw.pad(hw.job_worktree(r)[:22], 22)} {hw.pad(hw.job_kind(r)[:14], 14)} "
               f"{hw.fmt_age(dur) if dur is not None else '-'}")
        items.append({"id": f"log:{r.get('end')}:{r.get('worktree')}:{k}", "section": "RECENT", "row": row,
                      "detail": detail_recent(d, r, ctx["rows"], cols)})
    for why, n in ctx["denials"]:
        items.append({"id": f"denial:{why}", "section": "DENIED 1h", "row": f"{why}  {_dim(str(n) + 'x')}",
                      "detail": detail_denial(d, why, n, ctx.get("denial_rows", []), cols)})
    for rec in ctx["stale"]:
        items.append({"id": f"orphan:{rec.get('pid')}:{hw.job_worktree(rec)}", "section": "ORPHAN LOCKS",
                      "row": f"{hw.RED}✗{hw.RESET} {hw.pad(hw.job_worktree(rec)[:22], 22)} {_dim(hw.short_argv(rec, 50))}",
                      "detail": detail_lock(rec, cols, "orphan lock (dead pid, taken over next call)")})
    for info in ctx["strays"]:
        items.append({"id": f"rustc:{info.get('crate')}:{info.get('target')}", "section": "RUSTC OUTSIDE THE BROKER",
                      "row": hw.rustc_line(info, "", with_target=True), "detail": detail_stray(info, cols)})
    seen: dict[str, int] = {}
    for it in items:  # an id must name one item
        n = seen[it["id"]] = seen.get(it["id"], 0) + 1
        if n > 1:
            it["id"] += f"#{n}"
    return items


def item_ids(model: dict | None) -> list[str]:
    return [it["id"] for it in (model or {}).get("items", [])]


# ------------------------------------------------------------------ keys

def handle_key(state: dict, key: str | None, order: list[str]) -> dict:
    """The next key state of the broker screen: the trees screen's list keys, `o` for the overview,
    and in a detail up/down/PgUp/PgDn scroll (`off`). Pure."""
    screen = state.get("screen", "list")
    if screen == "list" and key == "o":
        return {**state, "screen": "list", "raw": not state.get("raw")}
    if screen == "detail":
        if key in ("esc", "backspace"):
            return {k: v for k, v in state.items() if k != "off"} | {"screen": "list"}
        step = {"down": 1, "j": 1, "up": -1, "k": -1, "pgdn": 10, "pgup": -10}.get(key or "")
        if step:
            return {**state, "off": max(0, int(state.get("off") or 0) + step)}
        return state
    if state.get("raw"):
        return state
    return tree_view.handle_key({k: v for k, v in state.items() if k != "off"}, key, order)


# ------------------------------------------------------------------ drawing

def render_list(model: dict, cols: int, rows: int, ui: dict) -> list[str]:
    hw = _hw()
    out = [tree_view.tabs("broker"), model.get("header") or ""]
    out += list(model.get("alerts") or [])
    items = model.get("items") or []
    sel = ui.get("sel")
    lines: list[tuple[str, str | None]] = []  # (text, item id of a selectable row)
    section = None
    for it in items:
        if it["section"] != section:
            section = it["section"]
            lines.append((f"{hw.YELLOW}{hw.BOLD}{section}{hw.RESET}", None))
        lines.append((("› " if it["id"] == sel else "  ") + it["row"], it["id"]))
    if not items:
        lines.append((_dim("(the broker is idle)"), None))
    room = max(1, rows - len(out) - 1)  # the last row is the hint
    if len(lines) > room:
        h = max(1, room - 2)  # two rows kept for the above / below notes
        ids = [i for _, i in lines]
        top = max(0, min(int(ui.get("top") or 0), len(lines) - h))
        if sel in ids:
            at = ids.index(sel)
            if at < top:
                top = at
            elif at >= top + h:
                top = at - h + 1
            if top > 0 and lines[top][1] is not None and lines[top - 1][1] is None:
                top -= 1  # a section heading stays with its first row
        if top == 0:
            h = room - 1  # no note above: the row goes to the list
        elif top + h >= len(lines):
            h = room - 1
            top = max(0, len(lines) - h)
        ui["top"], ui["page"] = top, h
        if top:
            out.append(_dim(f"… {top} above"))
        out += [t for t, _ in lines[top:top + h]]
        if top + h < len(lines):
            out.append(_dim(f"… {len(lines) - top - h} below"))
    else:
        out += [t for t, _ in lines]
        ui["page"] = max(1, len(lines))
    out = out[:max(1, rows - 1)]
    out.append(_dim(KEY_HINT))
    return [hw.clip(l, cols) for l in out[:rows]]


def render_detail(model: dict, cols: int, rows: int, ui: dict) -> list[str]:
    hw = _hw()
    item = next((it for it in model.get("items", []) if it["id"] == ui.get("sel")), None)
    if item is None:
        return [hw.clip(l, cols) for l in [_dim("[Esc] back"), _dim("this item is gone (finished or released)")]]
    body = [f"{_dim('[Esc] back')}   {_dim(item['section'])}"] + item["detail"]
    room = max(1, rows - 1)
    off = max(0, min(int(ui.get("off") or 0), max(0, len(body) - room)))
    ui["off"] = off
    shown = body[off:off + room]
    hint = DETAIL_HINT + (f"  ({off + 1}-{off + len(shown)}/{len(body)})" if len(body) > room else "")
    return [hw.clip(l, cols) for l in shown + [_dim(hint)]]


def render_broker(model: dict, raw: list[str], cols: int, rows: int, ui: dict) -> list[str]:
    """One screenful of the broker screen: the list, one item in detail, or (`o`) the old overview."""
    hw = _hw()
    if ui.get("screen") == "detail" and ui.get("sel"):
        return render_detail(model, cols, rows, ui)
    if ui.get("raw"):
        lines = [tree_view.tabs("broker")] + [hw.clip(l, cols) for l in raw[:rows - 2]]
        return lines + [_dim("o list · t trees · q quit")]
    return render_list(model, cols, rows, ui)
