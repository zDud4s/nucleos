#!/usr/bin/env python3
"""Lightweight detector for dev-machine slowdowns, read off heavy.py's log.jsonl.

Spec: 2026-12-14-dev-anomalies-design. Methodologically a port of core/src/token_efficiency.rs:
median + MAD baseline, a three-state verdict, a streak that `Undecidable` never resets, a dead
band for switching off, and a silence window after speaking.

Boundaries (fixed by the spec):
  * It only observes. It never stops a run, touches the broker or opens a ticket.
  * Fail-open: no data means `Undecidable`, and no error ever reaches the caller (`main` returns 0
    for `tick`, `evaluate` swallows per-row failures into `state["errors"]`).
  * Nothing here is wired into any Claude/daemon hook.

Window detectors (spec D7-D9) run once per evaluation, after the rows: D7 `branch_red_rate` (red
share of off-master gate runs, week against the week before, via tree_autonomy_rate.gate_review),
D8 `tree_health` (failed share of closed tree nodes, plus leaf exit-75 share), D9 `disk` (free
space of the dev home volume). They read compact records kept in `state["win"]` and the `extras`
readings (`tree_nodes`, `disk`) that `tick`/`replay` gather without ever raising.

`evaluate` is pure (state in, state out, no clock but the row timestamps and the `now` argument).
Everything that touches the disk lives below the "state" banner.
"""
from __future__ import annotations

import argparse
import copy
import json
import os
import shutil
import sqlite3
import sys
import time
from collections import Counter
from datetime import datetime, timedelta, timezone
from enum import Enum
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

# ----------------------------------------------------------------------------- thresholds

BASELINE_WINDOW = 30            # last valid samples per series
BASELINE_MAX_AGE_S = 30 * 86400
MIN_SAMPLES = 10                # below this: Undecidable
MIN_DISPERSION_PCT = 0.10       # dispersion floor: 10% of the median ...
MIN_DISPERSION_ABS = 5.0        # ... or 5 s
DRIFT_MIN_MEDIAN_S = 30.0       # build_drift/test_slow: a baseline median below this is undecidable
DRIFT_MADS = 5.0
DRIFT_RATIO = 1.5
DRIFT_ABS = 30.0
STREAK = 3                      # consecutive runs of the series before a drift speaks
P90_FACTOR = 1.5               # entry must also clear the series' own p90 (heavy-tailed workloads)
DEAD_BAND = 0.15
SILENCE_S = 24 * 3600
ACK_S = 7 * 86400
WEEK_S = 7 * 86400
WIN_KEEP_S = 14 * 86400         # compact run records kept for the window detectors

D7_MIN_GATES = 5
D7_RISE_ABS = 0.15
D7_RISE_RATIO = 1.5
D7_FLOOR = 0.30
D8_MIN_CLOSED = 10
D8_RISE_ABS = 0.10
D8_RISE_RATIO = 1.5
D8_LEAF_MIN_RUNS = 10
D8_LEAF_75_SHARE = 0.10
GIB = 1024 ** 3
D9_MIN_FREE = 30 * GIB
D9_MAX_LOSS = 10 * GIB
D9_WINDOW_S = 24 * 3600
EPS = 1e-9

HIT_COLD = 0.50                 # D2: hit rate below this ...
HIT_WARM = 0.85                 # ... in a series whose baseline is above this
# D5 extra condition (guessed, to calibrate with `replay`): a burst of exit-75 runs.
EXIT75_MIN_RUNS = 5
EXIT75_MIN_RATE = 0.25

EXIT_QUEUE_TIMEOUT = 75
EXIT_STALLED = 76

_WORK_FLAGS = {"--release", "-r", "--all-targets", "--workspace", "--all", "--lib", "--bins",
               "--tests", "--doc", "--all-features", "--no-default-features", "--no-run",
               "--no-fail-fast"}
_SHELLS = {"python", "python3", "py", "bash", "sh", "node"}


class Verdict(Enum):
    Firing = "firing"
    Quiet = "quiet"
    Undecidable = "undecidable"


# ----------------------------------------------------------------------------- series

def parse_ts(value) -> float | None:
    if not isinstance(value, str):
        return None
    try:
        return datetime.strptime(value, "%Y-%m-%dT%H:%M:%S%z").timestamp()
    except ValueError:
        try:
            return datetime.fromisoformat(value).timestamp()
        except ValueError:
            return None


def _tool_name(argv0: str) -> str:
    base = argv0.replace("\\", "/").rsplit("/", 1)[-1].lower()
    return base[:-4] if base.endswith(".exe") else base


def _has_filter(rest: list[str], sub: str) -> bool:
    """Whether the words after the subcommand carry a positional filter (a test or file name):
    a bare word that is not the value of a flag, the `run` of `nextest run` / `vitest run`, or after `--` a
    word that is not the value of a flag either."""
    if sub not in rest:
        return False
    tail = rest[rest.index(sub) + 1:]
    prev = ""
    for w in tail:
        if not w.startswith("-") and (not prev.startswith("-") or prev == "--"):
            if not (w in ("run", "list") and not prev):
                return True
        prev = w
    return False


def series_key(row: dict) -> str | None:
    """`kind|tool sub|-p crates|full|work flags` from the normalised argv: no worktree path, no
    test-name filter (everything after `--` and every positional after the subcommand)."""
    argv = row.get("argv")
    if not isinstance(argv, list) or not argv:
        return None
    words = [str(w) for w in argv if not str(w).startswith("…")]
    if not words:
        return None
    tool = _tool_name(words[0])
    rest = [w for w in words[1:] if not w.startswith("+")]
    crates: list[str] = []
    flags: list[str] = []
    sub = "-"
    if tool in _SHELLS:
        first = next((w for w in rest if not w.startswith("-")), "")
        sub = _tool_name(first.split()[0]) if first.split() else "-"
    else:
        before = rest[:rest.index("--")] if "--" in rest else rest
        sub = next((w for w in before if not w.startswith("-")), "-")
        # A test or file filter is not part of the key, but a filtered run and an unfiltered one
        # are different populations (seconds against minutes): mark the presence of a filter.
        if _has_filter(rest, sub):
            flags.append("filtered")
        i = 0
        while i < len(before):
            w = before[i]
            if w in ("-p", "--package") and i + 1 < len(before):
                crates.append(before[i + 1])
                i += 1
            elif w.startswith("--package=") or w.startswith("-p="):
                crates.append(w.split("=", 1)[1])
            elif w in _WORK_FLAGS:
                flags.append(w)
            i += 1
    full = "full" if row.get("full") is True else "-"
    return "|".join([str(row.get("kind") or "-"), f"{tool} {sub}",
                     "p:" + (",".join(sorted(set(crates))) or "-"), full,
                     " ".join(sorted(set(flags))) or "-"])


def is_valid(row: dict) -> bool:
    """Whether a run may enter a series baseline (spec: Series, exclusions)."""
    if row.get("exit") in (EXIT_QUEUE_TIMEOUT, EXIT_STALLED):
        return False
    if row.get("preempted") or row.get("fp_hit") or row.get("broker_error"):
        return False
    if row.get("cache_hit") or row.get("cache") == "hit":
        return False
    run_s = row.get("run_s")
    return isinstance(run_s, (int, float)) and run_s > 0


# ----------------------------------------------------------------------------- engine

def median(xs: list[float]) -> float:
    s = sorted(xs)
    n = len(s)
    if n == 0:
        return 0.0
    return s[n // 2] if n % 2 else (s[n // 2 - 1] + s[n // 2]) / 2


def mad(xs: list[float]) -> float:
    m = median(xs)
    return median([abs(x - m) for x in xs])


def thresholds(samples: list[float]) -> dict:
    med = median(samples)
    disp = max(mad(samples), MIN_DISPERSION_PCT * med, MIN_DISPERSION_ABS)
    xs = sorted(samples)
    # lower percentile over n-1: from 12 samples on, the two earlier samples of a streak cannot set it
    p90 = xs[int(0.9 * (len(xs) - 1))] if xs else 0.0
    entry = max(med + DRIFT_MADS * disp, DRIFT_RATIO * med, med + DRIFT_ABS, P90_FACTOR * p90)
    return {"median": med, "mad": mad(samples), "dispersion": disp, "entry": entry, "n": len(samples),
            "p90": p90}


def judge(value, samples: list[float], firing_now: bool = False) -> tuple[Verdict, str, dict]:
    """The three-state verdict for one measure. Fires only when the value is, at once, above
    median + 5 dispersions, above 1.5x the median and above median + 30 s. Once the signal is
    firing it only switches off below `entry * (1 - dead band)`."""
    if not isinstance(value, (int, float)):
        return Verdict.Undecidable, "no measure in this run", {}
    if len(samples) < MIN_SAMPLES:
        return Verdict.Undecidable, f"baseline has {len(samples)} samples (< {MIN_SAMPLES})", {}
    th = thresholds(samples)
    th["value"] = value
    if value > th["entry"]:
        return Verdict.Firing, "above the entry threshold", th
    if firing_now and value > th["entry"] * (1 - DEAD_BAND):
        return Verdict.Firing, "inside the dead band", th
    return Verdict.Quiet, "within baseline", th


def _baseline(entries: list, ts: float) -> list[float]:
    """The last <=30 samples of a series that are at most 30 days old at `ts`."""
    return [v for t, v in entries if t >= ts - BASELINE_MAX_AGE_S][-BASELINE_WINDOW:]


def _push(entries: list, ts: float, value: float) -> None:
    entries.append([ts, value])
    del entries[:-BASELINE_WINDOW]


# ----------------------------------------------------------------------------- signal state

def new_state() -> dict:
    return {"v": 1, "cursor": 0, "series": {}, "signals": {}, "acks": {},
            "flaky": {"names": {}, "colors": {}}, "stalls": {},
            "contention": {"hours": {}, "judged": 0}, "errors": 0,
            "win": [], "disk_samples": []}


def _sig(state: dict, signal: str, series: str) -> dict:
    return state["signals"].setdefault(f"{signal}|{series}", {
        "signal": signal, "series": series, "streak": 0, "firing": False, "verdict": "undecidable",
        "reason": "no data yet", "last_alert": 0.0, "ack_until": 0.0, "since": None, "info": {}})


def _silenced(state: dict, sig: dict, ts: float) -> bool:
    ack = max(sig.get("ack_until", 0.0), state["acks"].get(sig["signal"], 0.0))
    return ts < ack or ts - sig.get("last_alert", 0.0) < SILENCE_S


def _step(state: dict, signal: str, series: str, verdict: Verdict, reason: str, ts: float,
          need: int = STREAK, info: dict | None = None, src: str | None = None):
    """Advance one signal. Returns the `(sig, speaks)` pair. `Undecidable` records why but
    leaves the streak and the firing flag alone; `Quiet` resets both."""
    sig = _sig(state, signal, series)
    sig["verdict"], sig["reason"] = verdict.value, reason
    if info:
        sig["info"] = info
    if verdict is Verdict.Undecidable:
        return sig, False
    if verdict is Verdict.Quiet:
        sig["streak"], sig["firing"] = 0, False
        return sig, False
    sig["streak"] += 1
    if sig["streak"] == 1:
        sig["since"] = {"ts": ts, "src_state": src}
    if sig["streak"] < need:
        return sig, False
    sig["firing"] = True
    if _silenced(state, sig, ts):
        return sig, False
    sig["last_alert"] = ts
    return sig, True


def _alert(ts: float, signal: str, series: str, message: str, priority: str = "normal") -> dict:
    return {"ts": ts, "signal": signal, "series": series, "priority": priority, "message": message}


def _rate(row: dict):
    # Field names written by heavy.sccache_delta() into log.jsonl rows: sccache_hits, sccache_misses,
    # sccache_noncacheable (ints; absent when sccache stats were unavailable).
    hits, misses = row.get("sccache_hits"), row.get("sccache_misses")
    if not isinstance(hits, int) or not isinstance(misses, int) or hits + misses <= 0:
        return None
    return hits / (hits + misses)


def _fmt_rate(rate) -> str:
    return "n/a" if rate is None else f"{rate:.0%}"


# ----------------------------------------------------------------------------- detectors

def _drift(state, out, signal, label, metric, row, key, ts, entries):
    value = row.get(metric)
    samples = _baseline(entries, ts)
    spoke = _drift_step(state, out, signal, label, metric, row, ts, samples, value, key)
    wt = row.get("worktree")
    if isinstance(wt, str) and wt:
        # Same baseline, but the streak is also counted per (series, worktree): one slow worktree
        # fires while the series' fast runs elsewhere keep the series-wide streak at zero. When the
        # series streak spoke on this very run the worktree one stays silent (one alert, not two).
        _drift_step(state, out, signal, label, metric, row, ts, samples, value, f"{key}@{wt}",
                    quiet_out=spoke)
    if isinstance(value, (int, float)):
        _push(entries, ts, value)


def _drift_step(state, out, signal, label, metric, row, ts, samples, value, skey, quiet_out=False):
    sig = state["signals"].get(f"{signal}|{skey}")
    verdict, reason, th = judge(value, samples, bool(sig and sig["firing"]))
    if th and th["median"] < DRIFT_MIN_MEDIAN_S:
        # near-zero baseline (runs that did no work, e.g. warm cache-hit): a ratio against it is noise
        verdict, reason = Verdict.Undecidable, f"baseline median {th['median']:.0f}s (< {DRIFT_MIN_MEDIAN_S:.0f}s)"
    sig, speaks = _step(state, signal, skey, verdict, reason, ts, STREAK, th or None,
                        src=row.get("src_state"))
    if speaks and not quiet_out:
        first = (sig.get("since") or {}).get("src_state") or "?"
        out.append(_alert(ts, signal, skey,
                          f"{label} {metric} {value:.0f}s vs median {th['median']:.0f}s "
                          f"(x{value / max(th['median'], 1e-9):.1f}); sccache hit rate "
                          f"{_fmt_rate(_rate(row))}; first fired at src_state {str(first)[:10]}"))
    return speaks


def _d2(state, out, row, key, ts, entries):
    rate = _rate(row)
    if not row.get("compiled") or rate is None:
        _step(state, "sccache_cold", key, Verdict.Undecidable, "not a compiled run with sccache data", ts)
        return
    samples = _baseline(entries, ts)
    if len(samples) < MIN_SAMPLES:
        verdict, reason = Verdict.Undecidable, f"baseline has {len(samples)} samples (< {MIN_SAMPLES})"
    elif median(samples) <= HIT_WARM:
        verdict, reason = Verdict.Undecidable, "series baseline hit rate is not above 85%"
    elif rate < HIT_COLD:
        verdict, reason = Verdict.Firing, f"hit rate {rate:.0%} < 50%"
    else:
        verdict, reason = Verdict.Quiet, "hit rate normal"
    info = {"hit_rate": rate, "baseline_median": median(samples) if samples else None}
    sig, speaks = _step(state, "sccache_cold", key, verdict, reason, ts, STREAK, info,
                        src=row.get("src_state"))
    if speaks:
        out.append(_alert(ts, "sccache_cold", key,
                          f"sccache hit rate {rate:.0%} for {STREAK} compiled runs in a row "
                          f"(baseline median {median(samples):.0%})"))
    _push(entries, ts, rate)


def _argv_text(argv) -> str:
    """The command with the per-worktree path arguments removed."""
    out, skip = [], False
    for w in (str(a) for a in argv or []):
        if skip:
            skip = False
        elif w in ("--target-dir", "--manifest-path"):
            skip = True
        elif not w.startswith(("--target-dir=", "--manifest-path=")):
            out.append(w)
    return " ".join(out)


def _d4(state, out, row, key, ts):
    fl = state["flaky"]
    cutoff = ts - WEEK_S
    for name in row.get("tests_flaky_names") or []:
        evs = [t for t in fl["names"].get(name, []) if t >= cutoff] + [ts]
        fl["names"][name] = evs
        verdict = Verdict.Firing if len(evs) >= 2 else Verdict.Quiet
        sig, speaks = _step(state, "flaky", f"name:{name}", verdict,
                            f"{len(evs)} flaky occurrence(s) in 7 d", ts, need=1,
                            info={"count": len(evs)})
        sig["last_event"] = ts
        if speaks:
            out.append(_alert(ts, "flaky", f"name:{name}",
                              f"test `{name}` passed only on a retry {len(evs)}x in 7 d (series {key})"))
    # `src_state` is the tree id of the worktree content on disk, uncommitted edits included
    # (heavy_cache.source_state), so a red and a green on it ran the very same sources.
    src, color = row.get("src_state"), _test_color(row)
    if not src or color is None:
        return
    cmd = _argv_text(row.get("argv"))
    c = fl["colors"].setdefault(f"{cmd}@{src}", {"red": 0.0, "green": 0.0})
    c[color] = ts
    if c["red"] > 0 and c["green"] > 0 and c["red"] >= cutoff and c["green"] >= cutoff and not c.get("paired"):
        c["paired"] = True
        sig, speaks = _step(state, "flaky", f"argv:{cmd}", Verdict.Firing,
                            "red and green on the same sources", ts, need=1,
                            info={"src_state": str(src)})
        sig["last_event"] = ts
        if speaks:
            out.append(_alert(ts, "flaky", f"argv:{cmd}",
                              f"`{cmd}` went both red and green on the same sources "
                              f"(src_state {str(src)[:10]})"))


def _test_color(row: dict) -> str | None:
    """`red` when tests actually failed, `green` when tests ran and passed, else None: a compile
    error, a queue timeout, a stall, a preemption, a broker error or a cached result says nothing
    about the tests."""
    code = row.get("exit")
    if code in (EXIT_QUEUE_TIMEOUT, EXIT_STALLED, None) or row.get("preempted") or row.get("broker_error") \
            or row.get("cache_hit") or row.get("cache") == "hit" or row.get("fp_hit"):
        return None
    if code != 0:
        return "red" if (row.get("tests_failed") or 0) > 0 else None
    return "green" if row.get("tests_total") else None


def _d6(state, out, row, key, ts):
    if row.get("exit") != EXIT_STALLED:
        return
    akey = _argv_text(row.get("argv"))
    evs = [t for t in state["stalls"].get(akey, []) if t >= ts - WEEK_S] + [ts]
    state["stalls"][akey] = evs
    prio = "high" if len(evs) >= 2 else "normal"
    sig, speaks = _step(state, "stall", key, Verdict.Firing, f"exit 76 ({len(evs)}x in 7 d)", ts, need=1,
                        info={"count": len(evs), "priority": prio})
    sig["last_event"] = ts
    # the escalation to high is said once, even inside the 24 h silence of the first; an ack holds
    escalated = state.setdefault("stall_high", {})
    if len(evs) < 2:
        escalated.pop(akey, None)
    elif akey not in escalated:
        acked = ts < max(sig.get("ack_until", 0.0), state["acks"].get("stall", 0.0))
        if speaks or not acked:
            escalated[akey] = ts
            speaks = True
            sig["last_alert"] = ts
    if speaks:
        out.append(_alert(ts, "stall", key, f"run stalled (exit 76), {len(evs)}x for this command in 7 d",
                          prio))


def _d5_collect(state, row, ts):
    hours = state["contention"]["hours"]
    h = str(int(ts // 3600))
    b = hours.setdefault(h, {"waits": [], "n75": 0})
    # spec D5: slot wait + lock wait; the token queue is covered by the exit-75 rate
    wait = (row.get("wait_slot_s") or 0) + (row.get("wait_lock_s") or 0)
    b["waits"].append(round(float(wait), 2))
    if row.get("exit") == EXIT_QUEUE_TIMEOUT:
        b["n75"] += 1


def _d5_close(state, out, now, extras):
    con = state["contention"]
    closed = int(now // 3600)
    hours = {int(h): b for h, b in con["hours"].items() if len(b["waits"]) >= 3}
    for h in sorted(x for x in hours if con["judged"] < x < closed):
        b = hours[h]
        prior = [hours[x] for x in range(h - 168, h) if x in hours]
        p50 = median(b["waits"])
        verdict, reason, th = judge(p50, [median(x["waits"]) for x in prior])
        rate = b["n75"] / len(b["waits"])
        prior_n = sum(len(x["waits"]) for x in prior)
        prior_rate = (sum(x["n75"] for x in prior) / prior_n) if prior_n else 0.0
        if verdict is Verdict.Quiet and (
                b["n75"] >= EXIT75_MIN_RUNS and rate >= EXIT75_MIN_RATE and rate >= 2 * prior_rate + 0.05):
            verdict, reason = Verdict.Firing, f"exit-75 rate {rate:.0%} vs {prior_rate:.0%} before"
        ts = (h + 1) * 3600.0
        sig, speaks = _step(state, "contention", "global", verdict, reason, ts, need=STREAK,
                            info={**th, "exit75_rate": rate, "prior_exit75_rate": prior_rate})
        if speaks:
            why = (extras or {}).get("denial_reasons")
            dom = f"; dominant denial: {why.most_common(1)[0][0]}" if why else ""
            out.append(_alert(ts, "contention", "global",
                              f"p50 queue wait {p50:.0f}s (median {th.get('median', 0):.0f}s over the "
                              f"previous 7 d), {b['n75']} of {len(b['waits'])} runs timed out in the queue (exit 75, {rate:.0%}){dom}"))
    con["judged"] = max(con["judged"], closed - 1)
    for h in [h for h in con["hours"] if int(h) < closed - 8 * 24]:
        del con["hours"][h]


def _is_gate_argv(argv) -> bool:
    return isinstance(argv, list) and any(str(a).replace("\\", "/").endswith("gates.sh") for a in argv)


def _off_master(worktree) -> bool:
    w = str(worktree or "").replace("\\", "/").lower()
    return "/.claude/worktrees/" in w or "/.nucleos-trees/" in w


def _win_record(row: dict, ts: float) -> dict:
    return {"ts": ts, "exit": row.get("exit"), "worktree": row.get("worktree"),
            "agent": row.get("agent"), "gate": _is_gate_argv(row.get("argv")),
            "offmaster": _off_master(row.get("worktree"))}


def _d7(state, out, now):
    """Red share of off-master gate runs: the last 7 d against the 7 d before."""
    import tree_autonomy_rate as tar
    recs = [{"ts": datetime.fromtimestamp(w["ts"], timezone.utc).isoformat(), "argv": ["gates.sh"],
             "exit": w.get("exit")} for w in state["win"] if w.get("gate") and w.get("offmaster")]
    until = datetime.fromtimestamp(now, timezone.utc)
    res = tar.gate_review(recs, until - timedelta(days=7), until)
    cur, prev = res["current"], res["previous"]
    if cur["gates"] < D7_MIN_GATES or prev["gates"] < D7_MIN_GATES:
        verdict = Verdict.Undecidable
        reason = f"gates: {cur['gates']} now, {prev['gates']} before (< {D7_MIN_GATES} each)"
        rc = rp = None
    else:
        rc, rp = cur["red_rate"], prev["red_rate"]
        fire = rc - rp >= D7_RISE_ABS - EPS and rc >= D7_RISE_RATIO * rp - EPS and rc >= D7_FLOOR - EPS
        verdict = Verdict.Firing if fire else Verdict.Quiet
        reason = f"red share {rc:.0%} vs {rp:.0%} before"
    _, speaks = _step(state, "branch_red_rate", "gates", verdict, reason, now, need=1,
                      info={"current": cur, "previous": prev})
    if speaks:
        out.append(_alert(now, "branch_red_rate", "gates",
                          f"off-master gate red share {rc:.0%} ({cur['gates']} gates, 7 d) vs {rp:.0%} "
                          f"({prev['gates']} gates) the week before"))


def _d8(state, out, now, extras):
    tn = (extras or {}).get("tree_nodes")
    msgs: list[str] = []
    verdict, reason = Verdict.Quiet, "tree nodes healthy"
    info: dict = {}
    if not isinstance(tn, dict):
        verdict, reason = Verdict.Undecidable, "db unavailable"
    else:
        cur, prev = tn.get("cur") or {}, tn.get("prev") or {}
        cc, pc = cur.get("closed", 0), prev.get("closed", 0)
        if cc < D8_MIN_CLOSED or pc < D8_MIN_CLOSED:
            verdict = Verdict.Undecidable
            reason = f"closed nodes: {cc} now, {pc} before (< {D8_MIN_CLOSED} each)"
        else:
            sc, sp = cur.get("failed", 0) / cc, prev.get("failed", 0) / pc
            info = {"failed_share": sc, "prev_failed_share": sp}
            reason = f"failed share {sc:.0%} vs {sp:.0%} before"
            if sc - sp >= D8_RISE_ABS - EPS and sc >= D8_RISE_RATIO * sp - EPS:
                verdict = Verdict.Firing
                msgs.append(f"failed share of closed tree nodes {sc:.0%} ({cur.get('failed', 0)} of {cc}, 7 d) "
                            f"vs {sp:.0%} ({prev.get('failed', 0)} of {pc}) the week before")
    leaves = [w for w in state["win"] if str(w.get("agent") or "").startswith("leaf-")
              and w["ts"] >= now - WEEK_S]
    n75 = sum(1 for w in leaves if w.get("exit") == EXIT_QUEUE_TIMEOUT)
    if len(leaves) >= D8_LEAF_MIN_RUNS and n75 / len(leaves) > D8_LEAF_75_SHARE:
        verdict = Verdict.Firing
        reason = f"leaf exit-75 share {n75}/{len(leaves)}"
        info["leaf_exit75"] = {"runs": len(leaves), "n75": n75}
        msgs.append(f"{n75} of {len(leaves)} leaf runs in 7 d timed out in the queue (exit 75, "
                    f"{n75 / len(leaves):.0%}): leaves are probably running without the self-check")
    _, speaks = _step(state, "tree_health", "nodes", verdict, reason, now, need=1, info=info or None)
    if speaks:
        out.append(_alert(now, "tree_health", "nodes", "; ".join(msgs)))


def _d9(state, out, now, extras):
    disk = (extras or {}).get("disk")
    free = disk.get("free") if isinstance(disk, dict) else None
    if not isinstance(free, (int, float)):
        _step(state, "disk", "volume", Verdict.Undecidable, "no disk reading", now, need=1)
        return
    samples = [s for s in state["disk_samples"] if s[0] >= now - D9_WINDOW_S]
    loss = (samples[0][1] - free) if samples else 0
    state["disk_samples"] = samples + [[now, free]]
    why = []
    if free < D9_MIN_FREE:
        why.append(f"{free / GIB:.1f} GiB free (< {D9_MIN_FREE // GIB} GiB)")
    if loss > D9_MAX_LOSS:
        why.append(f"lost {loss / GIB:.1f} GiB in 24 h (> {D9_MAX_LOSS // GIB} GiB)")
    verdict = Verdict.Firing if why else Verdict.Quiet
    _, speaks = _step(state, "disk", "volume", verdict, "; ".join(why) or f"{free / GIB:.1f} GiB free",
                      now, need=1, info={"free": free, "loss_24h": loss})
    if speaks:
        out.append(_alert(now, "disk", "volume", "dev disk: " + "; ".join(why)))


INFLIGHT_MEDIAN_X = 3.0         # slow_inflight: elapsed above this many medians ...
INFLIGHT_P90_X = 2.0            # ... and above this many p90s of the series


def _inflight_limit(samples: list[float]) -> float | None:
    """The line a running job must cross to be slow, or None when the baseline cannot say."""
    if len(samples) < MIN_SAMPLES:
        return None
    th = thresholds(samples)
    if th["median"] <= 0:
        return None
    return max(INFLIGHT_MEDIAN_X * th["median"], INFLIGHT_P90_X * th["p90"])


def _inflight_job(state, out, job, now, live):
    argv = job.get("argv")
    start = job.get("start")
    if not isinstance(argv, list) or not isinstance(start, (int, float)):
        return
    key = series_key({"kind": job.get("kind"), "argv": argv, "full": job.get("full")})
    if key is None:
        return
    ser = state["series"].get(key) or {}
    wt = str(job.get("worktree") or "?")
    skey = f"{key}@{wt}#{job.get('pid')}"
    live.add(skey)
    elapsed = now - start
    why = None
    limit = _inflight_limit(_baseline(ser.get("run_s", []), now))
    if limit is not None and elapsed > limit:
        why = f"running {elapsed:.0f}s, limit {limit:.0f}s (3x median, 2x p90 of the series)"
    prog = job.get("progress") if isinstance(job.get("progress"), dict) else {}
    cs, td = prog.get("cpu_s"), prog.get("tests_done")
    if why is None and isinstance(cs, (int, float)) and isinstance(td, int) and td > 0:
        cl = _inflight_limit(_baseline(ser.get("cpu_per_test", []), now))
        if cl is not None and cs / td > cl:
            why = f"cpu_s {cs:.0f}s over {td} tests = {cs / td:.2f} s/test, limit {cl:.2f}"
    verdict = Verdict.Firing if why else Verdict.Quiet
    _, speaks = _step(state, "slow_inflight", skey, verdict, why or "within baseline", now, need=1)
    if speaks:
        out.append(_alert(now, "slow_inflight", skey,
                          f"in-flight job `{_argv_text(argv)}` in worktree {wt} (pid {job.get('pid')}): {why}"))


def _d10(state, out, now, extras):
    """In-flight: a job still running far past its series' baseline. Observe only. A signal
    resolves when its job leaves the broker's held set."""
    jobs = (extras or {}).get("running")
    if jobs is None:
        return  # no reading of the broker: leave signals as they are
    live: set = set()
    for job in jobs:
        try:
            if isinstance(job, dict):
                _inflight_job(state, out, job, now, live)
        except Exception:
            state["errors"] = state.get("errors", 0) + 1
    for sig in state["signals"].values():
        if sig["signal"] == "slow_inflight" and sig["firing"] and sig["series"] not in live:
            sig.update(firing=False, streak=0, verdict=Verdict.Quiet.value, reason="job ended")


def _process_row(state, out, row):
    ts = parse_ts(row.get("ts"))
    if ts is None:
        return
    state["win"].append(_win_record(row, ts))
    key = series_key(row)
    if key is None:
        return
    _d6(state, out, row, key, ts)
    _d5_collect(state, row, ts)
    if row.get("exit") not in (EXIT_QUEUE_TIMEOUT, EXIT_STALLED):
        _d4(state, out, row, key, ts)
    if not is_valid(row):
        return
    ser = state["series"].setdefault(key, {"cpu_s": [], "build_s": [], "test_s": [], "hit": [], "last": 0.0})
    ser["last"] = ts
    _push(ser.setdefault("run_s", []), ts, row["run_s"])
    td, cs = row.get("tests_done"), row.get("cpu_s")
    if isinstance(td, int) and td > 0 and isinstance(cs, (int, float)) and cs > 0:
        _push(ser.setdefault("cpu_per_test", []), ts, cs / td)
    # A script runner (the gate) is one long, mixed series: D7 covers the gate. The rest is split by
    # whether the run compiled, since a compiling run and a no-op one are different populations.
    if _tool_name(str(row.get("argv0") or (row.get("argv") or ["-"])[0])) not in _SHELLS:
        dkey = key + ("|compiled" if row.get("compiled") else "|warm")
        parts = state["series"].setdefault(dkey, {"cpu_s": [], "build_s": [], "test_s": [], "hit": [], "last": 0.0})
        parts["last"] = ts
        metric = "cpu_s" if isinstance(row.get("cpu_s"), (int, float)) else "build_s"
        # D1 measures compilation: a run that compiled nothing has no build to drift (its cpu_s is
        # the tests' time, which D3 judges).
        if row.get("compiled") and isinstance(row.get(metric), (int, float)):
            _drift(state, out, "build_drift", "build", metric, row, dkey, ts, parts[metric])
        if isinstance(row.get("test_s"), (int, float)):
            _drift(state, out, "test_slow", "test", "test_s", row, dkey, ts, parts["test_s"])
    _d2(state, out, row, key, ts, ser["hit"])


def _expire_events(state: dict, now: float) -> None:
    """Stall and flaky signals are raised by events, so nothing later judges them `Quiet`: they
    stop firing once their 7 d window holds no event."""
    for sig in state["signals"].values():
        if sig["signal"] in ("stall", "flaky") and sig["firing"]:
            last = sig.get("last_event") or (sig.get("since") or {}).get("ts") or 0.0
            if last < now - WEEK_S:
                sig.update(firing=False, streak=0, verdict=Verdict.Quiet.value, reason="no event in 7 d")
    colors = state["flaky"]["colors"]
    for k in [k for k, c in colors.items() if max(c["red"], c["green"]) < now - WEEK_S]:
        del colors[k]


def evaluate(rows: list[dict], state: dict | None, now: float | None = None,
             emit_after: float = 0.0, extras: dict | None = None) -> tuple[dict, list[dict]]:
    """Pure: fold `rows` into a copy of `state`; returns `(new_state, alerts)`. An alert older than
    `emit_after` still silences its signal but is not returned (first tick over an old log).
    A failure in one row is counted in `errors` and never raised."""
    st = copy.deepcopy(state) if state else new_state()
    for k, v in new_state().items():
        st.setdefault(k, v)
    out: list[dict] = []
    for row in rows:
        try:
            if isinstance(row, dict):
                _process_row(st, out, row)
        except Exception:
            st["errors"] = st.get("errors", 0) + 1
    now_t = time.time() if now is None else now
    try:
        _d5_close(st, out, now_t, extras)
    except Exception:
        st["errors"] = st.get("errors", 0) + 1
    st["win"] = [w for w in st["win"] if w.get("ts", 0) >= now_t - WIN_KEEP_S]
    for det in (lambda: _d7(st, out, now_t), lambda: _d8(st, out, now_t, extras),
                lambda: _d9(st, out, now_t, extras),
                lambda: _d10(st, out, now_t, extras)):
        try:
            det()
        except Exception:
            st["errors"] = st.get("errors", 0) + 1
    _expire_events(st, now_t)
    cutoff = now_t - BASELINE_MAX_AGE_S
    for k in [k for k, s in st["series"].items() if s.get("last", 0) < cutoff]:
        del st["series"][k]
    return st, [a for a in out if a["ts"] >= emit_after]


# ----------------------------------------------------------------------------- state (disk)

def heavy_dir() -> Path:
    """Same rule as heavy.state_dir(); not imported, to keep this script light."""
    override = os.environ.get("NUCLEOS_HEAVY_DIR")
    return Path(override) if override else Path.home() / ".nucleos" / "heavy"


def anomalies_dir(base: Path | None = None) -> Path:
    return (base or heavy_dir()) / "anomalies"


def write_atomic(path: Path, text: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(path.name + f".tmp{os.getpid()}")
    tmp.write_text(text, encoding="utf-8")
    os.replace(tmp, path)


def load_state(adir: Path) -> dict:
    try:
        st = json.loads((adir / "state.json").read_text(encoding="utf-8"))
        if isinstance(st, dict):
            for k, v in new_state().items():
                st.setdefault(k, v)
            return st
    except Exception:
        pass
    return new_state()


def save_state(adir: Path, state: dict) -> None:
    write_atomic(adir / "state.json", json.dumps(state, separators=(",", ":")))


def read_new_rows(log: Path, cursor: int) -> tuple[list[dict], int]:
    """Rows after byte `cursor`, complete lines only (terminated by `\\n`: brokers append
    concurrently). The returned cursor stops after the last complete line. A log that shrank
    (rotated) restarts from 0."""
    try:
        size = log.stat().st_size
    except OSError:
        return [], cursor
    if size < cursor:
        cursor = 0
    with open(log, "rb") as f:
        f.seek(cursor)
        data = f.read()
    end = data.rfind(b"\n") + 1
    rows = []
    for line in data[:end].splitlines():
        try:
            r = json.loads(line)
            if isinstance(r, dict):
                rows.append(r)
        except ValueError:
            continue
    return rows, cursor + end


def _denial_reasons(base: Path, since: float) -> Counter:
    c: Counter = Counter()
    try:
        size = (base / "denials.jsonl").stat().st_size
        with open(base / "denials.jsonl", "rb") as f:
            f.seek(max(0, size - 256 * 1024))
            for line in f.read().splitlines():
                try:
                    r = json.loads(line)
                    t = parse_ts(r.get("ts"))
                    if t is None or t >= since:
                        c[str(r.get("why"))] += 1
                except ValueError:
                    continue
    except OSError:
        pass
    return c


def dev_home() -> Path:
    override = os.environ.get("NUCLEOS_DEV_HOME")
    if override:
        return Path(override)
    return Path("C:\\nucleos-dev") if os.name == "nt" else Path.home() / ".nucleos-dev"


def read_disk(path: Path | None = None) -> dict | None:
    """Free bytes of the volume holding `path` (default: the dev home); None on any failure."""
    try:
        p = Path(path) if path is not None else dev_home()
        if not p.exists():
            return None
        return {"free": shutil.disk_usage(p).free}
    except Exception:
        return None


def _parse_closed(text) -> float | None:
    if not isinstance(text, str):
        return None
    try:
        dt = datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        return None
    return (dt if dt.tzinfo else dt.replace(tzinfo=timezone.utc)).timestamp()


def read_tree_nodes(db_path, now: float) -> dict | None:
    """Closed / failed work_nodes in the last 7 d (`cur`) and the 7 d before (`prev`). Read-only,
    short busy timeout; None when the db is missing, locked or not the expected schema."""
    conn = None
    try:
        if not os.path.isfile(db_path):
            return None
        conn = sqlite3.connect(Path(db_path).resolve().as_uri() + "?mode=ro", uri=True, timeout=1.0)
        rows = conn.execute("SELECT status, closed_at FROM work_nodes WHERE closed_at IS NOT NULL").fetchall()
    except Exception:
        return None
    finally:
        if conn is not None:
            conn.close()
    out = {"cur": {"closed": 0, "failed": 0}, "prev": {"closed": 0, "failed": 0}}
    for status, closed_at in rows:
        t = _parse_closed(closed_at)
        if t is None or t > now or t < now - 2 * WEEK_S:
            continue
        w = out["cur"] if t >= now - WEEK_S else out["prev"]
        w["closed"] += 1
        if status == "failed":
            w["failed"] += 1
    return out


def _default_db() -> str:
    return os.environ.get("NUCLEOS_DB") or os.path.join(
        os.environ.get("LOCALAPPDATA", ""), "nucleos", "NucleOS", "data", "nucleos.db")


def read_running(base: Path) -> list[dict] | None:
    """Jobs the broker holds now: `held/<pid>` (argv, worktree, kind; start = file mtime unless
    `acquired`) plus `progress/<pid>` (cpu_s, tests_done). Read-only; None when unreadable."""
    try:
        files = list((base / "held").iterdir())
    except OSError:
        return None
    jobs = []
    for f in files:
        try:
            rec = json.loads(f.read_text(encoding="utf-8"))
            if not isinstance(rec, dict) or not isinstance(rec.get("argv"), list):
                continue
            acq = rec.get("acquired")
            start = acq if isinstance(acq, (int, float)) else f.stat().st_mtime
            prog = {}
            try:
                p = json.loads((base / "progress" / f.name).read_text(encoding="utf-8"))
                prog = p if isinstance(p, dict) else {}
            except (OSError, ValueError):
                pass
            jobs.append({"pid": rec.get("pid"), "argv": rec["argv"], "kind": rec.get("kind"),
                         "worktree": rec.get("worktree"), "start": start, "progress": prog})
        except (OSError, ValueError):
            continue
    return jobs


def _window_extras(now: float, base: Path | None = None) -> dict:
    extras: dict = {}
    try:
        extras["running"] = read_running(base or heavy_dir())
    except Exception:
        extras["running"] = None
    try:
        extras["tree_nodes"] = read_tree_nodes(_default_db(), now)
    except Exception:
        extras["tree_nodes"] = None
    try:
        extras["disk"] = read_disk()
    except Exception:
        extras["disk"] = None
    return extras


def tick(base: Path | None = None, now: float | None = None) -> list[dict]:
    """One incremental evaluation. Never raises."""
    base = base or heavy_dir()
    adir = anomalies_dir(base)
    now = time.time() if now is None else now
    try:
        state = load_state(adir)
        rows, cursor = read_new_rows(base / "log.jsonl", state["cursor"])
        if state["cursor"] == 0:  # first tick: only the baseline window matters
            rows = [r for r in rows if (parse_ts(r.get("ts")) or 0) >= now - BASELINE_MAX_AGE_S]
        extras = {"denial_reasons": _denial_reasons(base, now - 3600), **_window_extras(now, base)}
        new, alerts = evaluate(rows, state, now, emit_after=now - 86400, extras=extras)
        new["cursor"] = cursor
        save_state(adir, new)
        if alerts:
            with open(adir / "history.jsonl", "a", encoding="utf-8") as f:
                for a in alerts:
                    f.write(json.dumps(a) + "\n")
        write_atomic(adir / "current.json", json.dumps(
            [s for s in new["signals"].values() if s["firing"]], indent=1))
        return alerts
    except Exception:
        return []
    finally:
        try:
            write_atomic(adir / "last_tick", str(now))
        except Exception:
            pass
        try:
            (adir / "tick.lock").unlink()
        except Exception:
            pass


def replay(base: Path | None, since_s: float, now: float | None = None) -> list[dict]:
    """Run over the log history without writing any state: a 30 d warm-up before the window so
    the baselines exist, alerts reported only from the window on."""
    base = base or heavy_dir()
    now = time.time() if now is None else now
    rows, _ = read_new_rows(base / "log.jsonl", 0)
    rows = [r for r in rows if (parse_ts(r.get("ts")) or 0) >= now - since_s - BASELINE_MAX_AGE_S]
    _, alerts = evaluate(rows, None, now, emit_after=now - since_s, extras={**_window_extras(now), "running": None})
    return alerts


# ----------------------------------------------------------------------------- CLI

def parse_span(text: str) -> float:
    text = text.strip().lower()
    mult = {"s": 1, "m": 60, "h": 3600, "d": 86400}.get(text[-1:], None)
    return float(text[:-1]) * mult if mult else float(text) * 86400


def cmd_report(base: Path, since_s: float, out=print) -> None:
    adir = anomalies_dir(base)
    state = load_state(adir)
    now = time.time()
    _expire_events(state, now)  # no tick may have run since the last event aged out
    out(f"signals ({len(state['signals'])}):")
    order = {"firing": 0, "quiet": 1, "undecidable": 2}
    for s in sorted(state["signals"].values(), key=lambda s: (order[s["verdict"]], s["signal"], s["series"])):
        flag = "FIRING" if s["firing"] else s["verdict"]
        out(f"  [{flag}] {s['signal']} | {s['series']} | streak {s['streak']} | {s['reason']}")
    out("alerts:")
    try:
        for line in (adir / "history.jsonl").read_text(encoding="utf-8").splitlines():
            a = json.loads(line)
            if a["ts"] >= now - since_s:
                when = time.strftime("%Y-%m-%d %H:%M", time.localtime(a["ts"]))
                out(f"  {when} [{a['priority']}] {a['signal']} | {a['series']}: {a['message']}")
    except (OSError, ValueError):
        pass


def _matches(sig: dict, signal: str, series: str | None) -> bool:
    return sig["signal"] == signal and (series is None or series in sig["series"])


def cmd_explain(base: Path, signal: str, series: str, out=print) -> int:
    state = load_state(anomalies_dir(base))
    hits = [s for s in state["signals"].values() if _matches(s, signal, series)]
    if not hits:
        out(f"no state for {signal} / {series}")
        return 1
    for s in hits:
        out(json.dumps(s, indent=1))
        ser = state["series"].get(s["series"])
        if ser:
            for m in ("cpu_s", "build_s", "test_s"):
                vals = [v for _, v in ser[m]]
                if len(vals) >= 1:
                    out(f"  {m} samples ({len(vals)}): {[round(v, 1) for v in vals]}  "
                        f"thresholds: {json.dumps(thresholds(vals))}")
    return 0


def cmd_ack(base: Path, signal: str, series: str | None, out=print) -> int:
    adir = anomalies_dir(base)
    state = load_state(adir)
    until = time.time() + ACK_S
    hits = [s for s in state["signals"].values() if _matches(s, signal, series)]
    for s in hits:
        s["ack_until"] = until
    if series is None:
        state["acks"][signal] = until
    elif not hits:
        _sig(state, signal, series)["ack_until"] = until
    save_state(adir, state)
    out(f"acked {signal} {series or '(all series)'} for 7 d")
    return 0


def main(argv: list[str] | None = None, base: Path | None = None) -> int:
    ap = argparse.ArgumentParser(prog="dev_anomalies")
    sub = ap.add_subparsers(dest="cmd", required=True)
    sub.add_parser("tick")
    p = sub.add_parser("report")
    p.add_argument("--since", default="7d")
    p = sub.add_parser("explain")
    p.add_argument("signal")
    p.add_argument("series")
    p = sub.add_parser("ack")
    p.add_argument("signal")
    p.add_argument("series", nargs="?")
    p = sub.add_parser("replay")
    p.add_argument("--since", default="30d")
    try:
        a = ap.parse_args(argv)
    except SystemExit as e:
        return int(e.code or 0)
    base = base or heavy_dir()
    try:
        if a.cmd == "tick":
            tick(base)
        elif a.cmd == "report":
            cmd_report(base, parse_span(a.since))
        elif a.cmd == "explain":
            return cmd_explain(base, a.signal, a.series)
        elif a.cmd == "ack":
            return cmd_ack(base, a.signal, a.series)
        elif a.cmd == "replay":
            alerts = replay(base, parse_span(a.since))
            for al in alerts:
                when = time.strftime("%Y-%m-%d %H:%M", time.localtime(al["ts"]))
                print(f"{when} [{al['priority']}] {al['signal']} | {al['series']}: {al['message']}")
            days = len({time.strftime("%Y-%m-%d", time.localtime(al["ts"])) for al in alerts})
            print(f"{len(alerts)} alert(s) over {a.since} ({days} day(s) with alerts)")
    except Exception as exc:  # fail-open: a detector problem is never a caller's problem
        print(f"dev_anomalies: {exc}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
