#!/usr/bin/env python3
"""Cost model and shadow admission for the machine-wide build broker.

Standard library only, and fail-open: heavy.py reaches this module through a guarded import,
and nothing here may raise into the broker. Admission is only OBSERVED (shadow mode): the
static capacity rule in heavy.py stays the one that decides.
"""

from __future__ import annotations

import json
import math
import os
import statistics
import time
from pathlib import Path

COST_VERSION = 1

# (tool, sub) -> (cores, mem_mb)
DEFAULTS: dict[tuple[str, str], tuple[float, float]] = {
    ("cargo", "test"): (2, 3072),
    ("cargo", "build"): (2, 3072),
    ("cargo", "nextest"): (5, 3072),
    ("cargo", "check"): (1.5, 2048),
    ("cargo", "clippy"): (1.5, 2048),
    ("npm", "test"): (8, 2048),
    ("npx", "vitest"): (4, 1536),
    ("npm", "exec:vitest"): (4, 1536),
    ("npx", "tsc"): (1.5, 1024),
    ("npm", "exec:tsc"): (1.5, 1024),
    ("go", "*"): (1, 512),
}

VALUE_FLAGS = frozenset(
    "-p --package --manifest-path --target-dir -j --jobs --features -F --config -Z "
    "--color --prefix -C --profile".split()
)
_SCRIPT_EXT = (".sh", ".py", ".ps1", ".mjs", ".js")
_PKG_TOOLS = ("cargo", "npm", "npx", "go")


# ----------------------------------------------------------------------------- class key


def _tool(argv: list[str]) -> str:
    name = Path(str(argv[0])).name.lower() if argv else "-"
    for ext in (".exe", ".cmd", ".bat"):
        if name.endswith(ext):
            name = name[: -len(ext)]
            break
    # One interpreter, one class: `python3` (macOS, Linux, a CI runner) and `python3.11` cost the
    # same as this machine's `python`, and would otherwise split one history across three keys.
    if name.startswith("python3"):
        return "python"
    return name


def _positionals(args: list[str]) -> tuple[list[str], dict[str, list[str]]]:
    """Positional words of `args`, and the values of every VALUE_FLAGS flag, by flag."""
    pos: list[str] = []
    vals: dict[str, list[str]] = {}
    i = 0
    while i < len(args):
        a = str(args[i])
        if a.startswith("+") and not pos:
            pass
        elif a.startswith("-") and a != "-":
            if a in VALUE_FLAGS:
                if i + 1 < len(args):
                    vals.setdefault(a, []).append(str(args[i + 1]))
                i += 1
            elif "=" in a and a.split("=", 1)[0] in VALUE_FLAGS:
                vals.setdefault(a.split("=", 1)[0], []).append(a.split("=", 1)[1])
        else:
            pos.append(a)
        i += 1
    return pos, vals


def _clean(path: str) -> str:
    s = str(path).replace("\\", "/")
    while len(s) > 1 and s.endswith("/"):
        s = s[:-1]
    return s or "-"


def class_key(argv: list[str], filtered: bool = False, compiled: bool = True) -> str:
    tool = _tool(argv)
    pos, vals = _positionals([str(a) for a in argv[1:]])
    scope = "-"
    if tool in _PKG_TOOLS:
        sub = pos[0] if pos else "-"
        if tool in ("npm", "npx") and sub in ("exec", "run"):
            rest = [w for w in pos[1:] if w != "--"]
            sub = "exec:" + rest[0] if rest else "exec:-"
        if tool == "cargo":
            pkgs = sorted(vals.get("-p", []) + vals.get("--package", []))
            if "--workspace" in argv or "--all" in argv:  # --all: cargo's older spelling
                scope = "ws"
            elif pkgs:
                scope = "+".join(pkgs)
        elif tool == "npm":
            if vals.get("--prefix"):
                scope = _clean(vals["--prefix"][0])
        elif tool == "go":
            if vals.get("-C"):
                scope = _clean(vals["-C"][0])
    else:
        first = pos[0] if pos else ""
        base = first.replace("\\", "/").rsplit("/", 1)[-1]
        sub = base if base.lower().endswith(_SCRIPT_EXT) else "-"
    f = "f" if filtered else "a"
    c = "n" if (tool == "cargo" and not compiled) else "c"
    return f"{tool}|{sub}|{scope}|{f}|{c}"


def default_cost(cls: str, weight: int = 1) -> tuple[float, float]:
    parts = str(cls).split("|")
    tool = parts[0] if parts else ""
    sub = parts[1] if len(parts) > 1 else "-"
    for key in ((tool, sub), (tool, "*")):
        if key in DEFAULTS:
            c, m = DEFAULTS[key]
            return (float(c), float(m))
    w = max(1, int(weight or 1))
    return (2.0 * w, 2048.0 * w)


# ----------------------------------------------------------------------------- measurement


def _p90(values: list[float]) -> float:
    s = sorted(values)
    return s[max(0, math.ceil(0.9 * len(s)) - 1)]


def cores_p90(trace: list[tuple[float, float]], window_s: float = 2.0) -> float | None:
    try:
        if not trace:
            return None
        t_a, cpu_a = trace[0]
        rates: list[float] = []
        for t, cpu in trace[1:]:
            if t - t_a >= window_s:
                rates.append((cpu - cpu_a) / (t - t_a))
                t_a, cpu_a = t, cpu
        if not rates:
            return None
        return round(_p90(rates), 2)
    except Exception:
        return None


def _job_ext_info(job):
    """The job object's JOBOBJECT_EXTENDED_LIMIT_INFORMATION (IoInfo + peak memory), or None
    when not on Windows, without a job, or when the query fails."""
    if os.name != "nt" or not job:
        return None
    try:
        import ctypes
        from ctypes import wintypes

        class BASIC(ctypes.Structure):
            _fields_ = [
                ("PerProcessUserTimeLimit", ctypes.c_int64),
                ("PerJobUserTimeLimit", ctypes.c_int64),
                ("LimitFlags", wintypes.DWORD),
                ("MinimumWorkingSetSize", ctypes.c_size_t),
                ("MaximumWorkingSetSize", ctypes.c_size_t),
                ("ActiveProcessLimit", wintypes.DWORD),
                ("Affinity", ctypes.c_size_t),
                ("PriorityClass", wintypes.DWORD),
                ("SchedulingClass", wintypes.DWORD),
            ]

        class IO(ctypes.Structure):
            _fields_ = [(n, ctypes.c_uint64) for n in (
                "ReadOperationCount", "WriteOperationCount", "OtherOperationCount",
                "ReadTransferCount", "WriteTransferCount", "OtherTransferCount")]

        class EXT(ctypes.Structure):
            _fields_ = [
                ("BasicLimitInformation", BASIC),
                ("IoInfo", IO),
                ("ProcessMemoryLimit", ctypes.c_size_t),
                ("JobMemoryLimit", ctypes.c_size_t),
                ("PeakProcessMemoryUsed", ctypes.c_size_t),
                ("PeakJobMemoryUsed", ctypes.c_size_t),
            ]

        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.QueryInformationJobObject.argtypes = [
            wintypes.HANDLE, ctypes.c_int, ctypes.c_void_p, wintypes.DWORD, ctypes.c_void_p]
        k32.QueryInformationJobObject.restype = wintypes.BOOL
        info = EXT()
        if not k32.QueryInformationJobObject(job, 9, ctypes.byref(info), ctypes.sizeof(info), None):
            return None
        return info
    except Exception:
        return None


def job_peak_mem_mb(job) -> float | None:
    info = _job_ext_info(job)
    if info is None:
        return None
    try:
        peak = info.PeakJobMemoryUsed
        if not peak:
            return None
        return round(peak / 2**20, 1)
    except Exception:
        return None


def job_write_mb(job) -> float | None:
    """MB the job's processes wrote (IoInfo.WriteTransferCount), 0.0 for zero bytes; None when
    unknown (not Windows, no job, query failed)."""
    info = _job_ext_info(job)
    if info is None:
        return None
    try:
        return round(info.IoInfo.WriteTransferCount / 2**20, 1)
    except Exception:
        return None


def measure_fields(stats: dict, run_s: float, job) -> dict:
    try:
        cpu_s = (stats or {}).get("cpu_s")
        avg = None
        if cpu_s and run_s and cpu_s > 0 and run_s > 0:
            avg = round(cpu_s / run_s, 2)
        return {
            "peak_mem_mb": job_peak_mem_mb(job),
            "cores_avg": avg,
            "cores_p90": cores_p90((stats or {}).get("cpu_trace") or []),
            "write_mb": job_write_mb(job),
        }
    except Exception:
        return {"peak_mem_mb": None, "cores_avg": None, "cores_p90": None, "write_mb": None}


# ----------------------------------------------------------------------------- cost model


def _ts_epoch(ts) -> float | None:
    from datetime import datetime

    try:
        return datetime.strptime(str(ts), "%Y-%m-%dT%H:%M:%S%z").timestamp()
    except Exception:
        return None


def _num(v) -> bool:
    return isinstance(v, (int, float)) and not isinstance(v, bool)


def build_costs(rows: list[dict], now: float | None = None, n: int = 20,
                min_run_s: float = 20.0, days: float = 30.0, min_n: int = 3) -> dict:
    now = time.time() if now is None else now
    groups: dict[str, list[dict]] = {}
    for r in rows:
        if not isinstance(r, dict) or not isinstance(r.get("cls"), str):
            continue
        run_s = r.get("run_s")
        if not _num(run_s) or run_s < min_run_s:
            continue
        t = _ts_epoch(r.get("ts"))
        if t is None or now - t > days * 86400:
            continue
        groups.setdefault(r["cls"], []).append(r)
    classes: dict[str, dict] = {}
    for cls, grp in groups.items():
        grp = grp[-n:]
        if len(grp) < min_n:
            continue
        d_cores, d_mem = default_cost(cls)
        cs = [r["cores_p90"] for r in grp if _num(r.get("cores_p90"))]
        ms = [r["peak_mem_mb"] for r in grp if _num(r.get("peak_mem_mb"))]
        classes[cls] = {
            "cores": _p90(cs) if cs else d_cores,
            "mem_mb": _p90(ms) if ms else d_mem,
            "n": len(grp),
        }
    return {"v": COST_VERSION, "built": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "classes": classes}


def load_costs(directory: Path) -> dict:
    try:
        data = json.loads((Path(directory) / "costs.json").read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except Exception:
        return {}


def _may_write(directory) -> bool:
    """False when a newer broker version owns `directory` (heavy_broker_mark); fail-open."""
    try:
        import heavy_broker_mark

        return heavy_broker_mark.may_write(directory)
    except Exception:
        return True


def rebuild_costs(directory: Path, max_age_s: float = 600.0, tail_bytes: int = 4_000_000) -> None:
    try:
        d = Path(directory)
        target = d / "costs.json"
        try:
            if time.time() - target.stat().st_mtime < max_age_s:
                return
        except OSError:
            pass
        log = d / "log.jsonl"
        if not log.exists():
            return
        with open(log, "rb") as fh:
            size = fh.seek(0, os.SEEK_END)
            seeked = size > tail_bytes
            fh.seek(max(0, size - tail_bytes))
            raw = fh.read()
        lines = raw.decode("utf-8", errors="replace").splitlines()
        if seeked and lines:
            lines = lines[1:]
        rows = []
        for line in lines:
            try:
                rows.append(json.loads(line))
            except ValueError:
                continue
        costs = build_costs(rows)
        if not _may_write(d):
            return
        tmp = d / "costs.json.tmp"
        tmp.write_text(json.dumps(costs), encoding="utf-8")
        os.replace(tmp, target)
    except Exception:
        return


# ----------------------------------------------------------------------------- light lane
#
# A class that has proven small (a few hundred MB, seconds of CPU) may start while the token
# budget is full. It uses its own model, `light.json`, so `costs.json` keeps its format: an old
# broker reads the same state dir and simply ignores the file.

LIGHT_VERSION = 1
LIGHT_MEM_MB = 1536   # p90 peak memory
LIGHT_RUN_S = 180     # p90 run time
LIGHT_CORES = 3       # p90 of the per-run average cores
LIGHT_MIN_N = 5       # runs needed before a class is trusted
LIGHT_MAX_DEFAULT = 2
LIGHT_MARGIN_MB_DEFAULT = 1024


def light_enabled() -> bool:
    return os.environ.get("NUCLEOS_HEAVY_LIGHT", "").strip() != "0"


def light_max() -> int:
    """Light runs allowed at once (NUCLEOS_HEAVY_LIGHT_MAX); an unreadable value is the default."""
    try:
        return max(0, int(os.environ.get("NUCLEOS_HEAVY_LIGHT_MAX", "").strip()))
    except ValueError:
        return LIGHT_MAX_DEFAULT


def light_margin_mb() -> int:
    """Memory that must stay available on top of a light run's own p90."""
    return int(_env_pos("NUCLEOS_HEAVY_LIGHT_MARGIN_MB", LIGHT_MARGIN_MB_DEFAULT))


def _is_light(n, mem, run, cores, min_n: int = LIGHT_MIN_N) -> bool:
    return (_num(n) and _num(mem) and _num(run) and _num(cores)
            and n >= min_n and mem <= LIGHT_MEM_MB and run <= LIGHT_RUN_S
            and cores <= LIGHT_CORES)


def build_light(rows: list[dict], now: float | None = None, n: int = 20,
                min_n: int = LIGHT_MIN_N, days: float = 30.0) -> dict:
    """Per class, over its last `n` complete rows of any duration: p90 memory, run time and
    average cores, and whether they are small enough to run beside a full budget."""
    now = time.time() if now is None else now
    groups: dict[str, list[dict]] = {}
    for r in rows:
        if not isinstance(r, dict) or not isinstance(r.get("cls"), str):
            continue
        if not (_num(r.get("peak_mem_mb")) and _num(r.get("cores_avg"))
                and _num(r.get("run_s"))):
            continue
        t = _ts_epoch(r.get("ts"))
        if t is None or now - t > days * 86400:
            continue
        groups.setdefault(r["cls"], []).append(r)
    classes: dict[str, dict] = {}
    for cls, grp in groups.items():
        grp = grp[-n:]
        mem = _p90([r["peak_mem_mb"] for r in grp])
        run = _p90([r["run_s"] for r in grp])
        cores = _p90([r["cores_avg"] for r in grp])
        classes[cls] = {"n": len(grp), "mem_mb": mem, "run_s": run, "cores": cores,
                        "light": _is_light(len(grp), mem, run, cores, min_n)}
    return {"v": LIGHT_VERSION, "built": time.strftime("%Y-%m-%dT%H:%M:%S%z"), "classes": classes}


def load_light(directory: Path) -> dict:
    try:
        data = json.loads((Path(directory) / "light.json").read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except Exception:
        return {}


def rebuild_light(directory: Path, max_age_s: float = 600.0, tail_bytes: int = 4_000_000) -> None:
    """Rewrite light.json from the log's tail, at most every `max_age_s`. Never raises, and
    never touches costs.json."""
    try:
        d = Path(directory)
        target = d / "light.json"
        try:
            if time.time() - target.stat().st_mtime < max_age_s:
                return
        except OSError:
            pass
        log = d / "log.jsonl"
        if not log.exists():
            return
        with open(log, "rb") as fh:
            size = fh.seek(0, os.SEEK_END)
            seeked = size > tail_bytes
            fh.seek(max(0, size - tail_bytes))
            raw = fh.read()
        lines = raw.decode("utf-8", errors="replace").splitlines()
        if seeked and lines:
            lines = lines[1:]
        rows = []
        for line in lines:
            try:
                rows.append(json.loads(line))
            except ValueError:
                continue
        if not _may_write(d):
            return
        tmp = d / "light.json.tmp"
        tmp.write_text(json.dumps(build_light(rows)), encoding="utf-8")
        os.replace(tmp, target)
    except Exception:
        return


def light_entry(light: dict, cls: str) -> dict | None:
    """The class's entry when its own numbers say light. The stored flag is not trusted: a
    hand-edited or older file must not admit a class the thresholds would refuse."""
    try:
        e = ((light or {}).get("classes") or {}).get(cls)
        if isinstance(e, dict) and _is_light(
                e.get("n"), e.get("mem_mb"), e.get("run_s"), e.get("cores")):
            return e
    except Exception:
        pass
    return None


LIGHT_TOOL_MAX_DEFAULT = 2

# Static light entries for go/npx verification classes, used only when light.json has no
# qualifying entry for the class. Measured 2026-12-07 (broker log): go ran median 1 s / p90 10 s
# but waited p90 976 s; npx vitest/tsc ran median 60 s / p90 146 s but waited p90 2161 s. The
# learned thresholds refuse them (go test p90 2.5 GB / 190 s, vitest 4.3 GB / 7.5 cores), so
# mem/cores here are the measured peaks rounded up: `light_fits` then only admits one while the
# machine really has that room. `go build` is left out: it is build work that writes to disk.
# (tool, sub) -> (mem_mb, run_s, cores)
_TOOL_LIGHT: dict[tuple[str, str], tuple[float, float, float]] = {
    ("go", "test"): (2560.0, 10.0, 1.0),
    ("go", "vet"): (1024.0, 10.0, 1.0),
    ("npx", "vitest"): (4608.0, 146.0, 8.0),
    ("npm", "exec:vitest"): (4608.0, 146.0, 8.0),
    ("npx", "tsc"): (1536.0, 146.0, 1.5),
    ("npm", "exec:tsc"): (1536.0, 146.0, 1.5),
}


def light_tool_max() -> int:
    """Static-fallback (go/npx) light runs allowed at once (NUCLEOS_HEAVY_LIGHT_TOOL_MAX). They
    have their own cap so a few long vitest runs never take the places python/fmt steps use."""
    try:
        return max(0, int(os.environ.get("NUCLEOS_HEAVY_LIGHT_TOOL_MAX", "").strip()))
    except ValueError:
        return LIGHT_TOOL_MAX_DEFAULT


def tool_light_entry(cls: str) -> dict | None:
    """The static light entry of a go/npx class, or None (cargo and everything else)."""
    parts = str(cls).split("|")
    v = _TOOL_LIGHT.get((parts[0], parts[1] if len(parts) > 1 else "-"))
    if v is None:
        return None
    return {"n": 0, "mem_mb": v[0], "run_s": v[1], "cores": v[2], "light": True}


def light_fits(entry: dict, p: dict, margin: float | None = None) -> tuple[bool, dict]:
    """Room for one light run now: its memory plus a margin is available, and the CPUs
    already busy leave it its cores with one to spare."""
    margin = light_margin_mb() if margin is None else margin
    avail = float(p.get("avail_mb") or 0)
    busy = p.get("busy_cores")
    need_mem = float(entry["mem_mb"]) + margin
    ok = avail >= need_mem
    if ok and _num(busy):
        ok = busy + float(entry["cores"]) <= float(p.get("logical") or 1) - 1
    return ok, {
        "avail_mb": round(avail, 1), "need_mem_mb": round(need_mem, 1),
        "busy_cores": round(busy, 1) if _num(busy) else None, "cores": entry.get("cores"),
    }


def predict(costs: dict, cls: str, weight: int = 1) -> tuple[float, float]:
    try:
        e = (costs or {}).get("classes", {}).get(cls)
        if isinstance(e, dict) and _num(e.get("cores")) and _num(e.get("mem_mb")):
            return (e["cores"], e["mem_mb"])
        # A workspace run builds every member, so an unseen one is predicted as the largest
        # known class of the same tool, subcommand and compiled flag (measured 2026-10-22: the
        # first `cargo check --workspace` got the static 2 GB and peaked at 6 GB).
        tool, sub, scope, _, comp = (str(cls).split("|") + [""] * 5)[:5]
        if scope == "ws":
            same = []
            for k, v in (costs or {}).get("classes", {}).items():
                kp = str(k).split("|")
                if (len(kp) == 5 and (kp[0], kp[1], kp[4]) == (tool, sub, comp)
                        and isinstance(v, dict) and _num(v.get("cores"))
                        and _num(v.get("mem_mb"))):
                    same.append(v)
            if same:
                return (max(v["cores"] for v in same), max(v["mem_mb"] for v in same))
    except Exception:
        pass
    return default_cost(cls, weight)


# ----------------------------------------------------------------------------- admission


def _env_pos(name: str, default: float) -> float:
    try:
        v = float(os.environ.get(name, ""))
        return v if v > 0 else default
    except ValueError:
        return default


def settle_s() -> float:
    """The settle window in seconds: NUCLEOS_HEAVY_SETTLE_S, default 8. Unlike _env_pos, 0 is a
    value (it turns the window off); a negative or unparsable one falls back to the default."""
    try:
        v = float(os.environ.get("NUCLEOS_HEAVY_SETTLE_S", ""))
        return v if v >= 0 else 8.0
    except ValueError:
        return 8.0


# ----------------------------------------------------------------------------- disk pressure


def _win_disk_sample(paths, window_s: float) -> dict | None:
    """One Windows PDH sample of the physical disks: `\\PhysicalDisk(*)\\% Idle Time` and
    `\\PhysicalDisk(*)\\Avg. Disk Queue Length`, taken `window_s` seconds apart (a rate counter
    needs two collections). The instances kept are those whose drive letter matches the drive of
    any of `paths` (instance names look like `0 C:` or `1 D: E:`); when none match, every
    instance but `_Total`. Returns {"busy_pct", "queue", "disks", "ts"} where busy_pct is the
    highest `100 - idle` over the selected instances and queue the highest queue length (None if
    that counter failed). None on any error or when no instance is found. Blocks for `window_s`."""
    if os.name != "nt":
        return None
    try:
        import ctypes

        class VALUE(ctypes.Structure):
            # PDH_FMT_COUNTERVALUE with only the double member of the union; the 8-byte
            # alignment padding after CStatus is what ctypes inserts for the c_double.
            _fields_ = [("CStatus", ctypes.c_uint32), ("doubleValue", ctypes.c_double)]

        class ITEM(ctypes.Structure):
            _fields_ = [("szName", ctypes.c_wchar_p), ("FmtValue", VALUE)]

        pdh = ctypes.WinDLL("pdh")
        pdh.PdhOpenQueryW.argtypes = [ctypes.c_wchar_p, ctypes.c_size_t,
                                      ctypes.POINTER(ctypes.c_void_p)]
        pdh.PdhAddEnglishCounterW.argtypes = [ctypes.c_void_p, ctypes.c_wchar_p, ctypes.c_size_t,
                                              ctypes.POINTER(ctypes.c_void_p)]
        pdh.PdhCollectQueryData.argtypes = [ctypes.c_void_p]
        pdh.PdhGetFormattedCounterArrayW.argtypes = [
            ctypes.c_void_p, ctypes.c_uint32, ctypes.POINTER(ctypes.c_uint32),
            ctypes.POINTER(ctypes.c_uint32), ctypes.c_void_p]
        pdh.PdhCloseQuery.argtypes = [ctypes.c_void_p]
        for fn in (pdh.PdhOpenQueryW, pdh.PdhAddEnglishCounterW, pdh.PdhCollectQueryData,
                   pdh.PdhGetFormattedCounterArrayW, pdh.PdhCloseQuery):
            fn.restype = ctypes.c_uint32

        pdh_fmt_double = 0x200
        more_data = 0x800007D2

        def read_array(hcounter) -> dict:
            size = ctypes.c_uint32(0)
            count = ctypes.c_uint32(0)
            st = pdh.PdhGetFormattedCounterArrayW(
                hcounter, pdh_fmt_double, ctypes.byref(size), ctypes.byref(count), None)
            if (st & 0xFFFFFFFF) != more_data:
                raise OSError(f"PdhGetFormattedCounterArrayW sizing: {st & 0xFFFFFFFF:#x}")
            buf = ctypes.create_string_buffer(size.value)
            st = pdh.PdhGetFormattedCounterArrayW(
                hcounter, pdh_fmt_double, ctypes.byref(size), ctypes.byref(count), buf)
            if (st & 0xFFFFFFFF) != 0:
                raise OSError(f"PdhGetFormattedCounterArrayW: {st & 0xFFFFFFFF:#x}")
            items = ctypes.cast(buf, ctypes.POINTER(ITEM))
            out: dict = {}
            for i in range(count.value):
                it = items[i]
                # 0 = valid data, 1 = new data; anything else carries no usable number.
                if it.FmtValue.CStatus in (0, 1) and it.szName:
                    out[it.szName] = it.FmtValue.doubleValue
            return out

        hquery = ctypes.c_void_p()
        if pdh.PdhOpenQueryW(None, 0, ctypes.byref(hquery)) != 0:
            return None
        try:
            h_idle = ctypes.c_void_p()
            if pdh.PdhAddEnglishCounterW(
                    hquery, r"\PhysicalDisk(*)\% Idle Time", 0, ctypes.byref(h_idle)) != 0:
                return None
            h_queue = ctypes.c_void_p()
            if pdh.PdhAddEnglishCounterW(
                    hquery, r"\PhysicalDisk(*)\Avg. Disk Queue Length", 0,
                    ctypes.byref(h_queue)) != 0:
                h_queue = None
            pdh.PdhCollectQueryData(hquery)
            time.sleep(window_s)
            if pdh.PdhCollectQueryData(hquery) != 0:
                return None
            idle = read_array(h_idle)
            try:
                queue = read_array(h_queue) if h_queue is not None else {}
            except Exception:
                queue = {}
        finally:
            pdh.PdhCloseQuery(hquery)

        drives = set()
        for p in paths or []:
            d = os.path.splitdrive(os.path.abspath(str(p)))[0].upper()
            if d:
                drives.add(d)
        names = [n for n in idle if n.upper() != "_TOTAL"]
        picked = [n for n in names if drives & set(n.upper().split())] or names
        if not picked:
            return None
        busy = max(max(0.0, min(100.0, 100.0 - idle[n])) for n in picked)
        qs = [queue[n] for n in picked if n in queue]
        q = round(max(qs), 2) if qs else None
        return {"busy_pct": round(busy, 1), "queue": q, "disks": picked, "ts": time.time()}
    except Exception:
        return None


def disk_threshold() -> float:
    """Busy percentage from which the disk counts as saturated: NUCLEOS_HEAVY_DISK_BUSY_PCT,
    default 90. An explicit 0 switches the disk gate off (0.0); garbage or a negative value
    takes the default. (Its own parse: `_env_pos` would turn 0 into the default.)"""
    try:
        v = float(os.environ.get("NUCLEOS_HEAVY_DISK_BUSY_PCT", ""))
    except ValueError:
        return 90.0
    return v if v >= 0 else 90.0


DEFAULT_SUSTAINED_PCT = 80.0
DEFAULT_SUSTAINED_N = 4
DEFAULT_SUSTAINED_S = 60.0
HIST_NAME = "disk_hist.json"


def disk_sustained(disk, now=None) -> float | None:
    """The lowest busy % of the recent samples when the disk has been busy above the SUSTAINED
    threshold in at least N consecutive recent samples, else None. `disk["hist"]` is a list of
    [ts, busy_pct] (or bare busy numbers: always recent), oldest first, kept by disk_probe.
    Tunables: NUCLEOS_HEAVY_DISK_SUSTAINED_PCT (default 80; 0 = off),
    NUCLEOS_HEAVY_DISK_SUSTAINED_N (default 4 samples), NUCLEOS_HEAVY_DISK_SUSTAINED_S (default
    60: samples older than this are ignored). Heavy admission only; never raises."""
    try:
        if not isinstance(disk, dict):
            return None
        try:
            thr = float(os.environ.get("NUCLEOS_HEAVY_DISK_SUSTAINED_PCT", ""))
            if thr < 0:
                thr = DEFAULT_SUSTAINED_PCT
        except ValueError:
            thr = DEFAULT_SUSTAINED_PCT
        if thr <= 0:
            return None
        n = int(_env_pos("NUCLEOS_HEAVY_DISK_SUSTAINED_N", float(DEFAULT_SUSTAINED_N)))
        win = _env_pos("NUCLEOS_HEAVY_DISK_SUSTAINED_S", DEFAULT_SUSTAINED_S)
        t = time.time() if now is None else now
        vals: list[float] = []
        for e in disk.get("hist") or []:
            if isinstance(e, (list, tuple)) and len(e) == 2:
                ts, b = e
                if not _num(ts) or t - ts > win:
                    continue
            else:
                b = e
            if _num(b):
                vals.append(float(b))
        tail = vals[-max(1, n):]
        if len(tail) >= max(1, n) and min(tail) >= thr:
            return min(tail)
        return None
    except Exception:
        return None


def _record_hist(cache_dir, s: dict, now: float) -> None:
    """Append sample `s` to disk_hist.json in `cache_dir` (last 20 samples within 5 minutes) and
    set s["hist"]. Best effort (concurrent writers may drop a sample)."""
    try:
        path = Path(cache_dir) / HIST_NAME
        try:
            h = json.loads(path.read_text(encoding="utf-8"))
            h = [e for e in h if isinstance(e, list) and len(e) == 2 and _num(e[0])
                 and _num(e[1]) and 0 <= now - e[0] <= 300] if isinstance(h, list) else []
        except Exception:
            h = []
        if _num(s.get("busy_pct")):
            h.append([now, s["busy_pct"]])
        h = h[-20:]
        s["hist"] = h
        if not _may_write(cache_dir):
            return
        tmp = path.with_name(f"{HIST_NAME}.{os.getpid()}.tmp")
        tmp.write_text(json.dumps(h), encoding="utf-8")
        os.replace(tmp, path)
    except Exception:
        pass


def disk_saturated(disk) -> float | None:
    """The disk's busy percentage when `disk` (a disk_probe record) says it is saturated, else
    None. Saturated means busy_pct >= disk_threshold() (NUCLEOS_HEAVY_DISK_BUSY_PCT, default 90,
    0 = off) and, only when NUCLEOS_HEAVY_DISK_QUEUE is above 0 (default off), also queue >= that
    value. A missing or non-numeric busy_pct (or queue, when the queue gate is on) is no signal
    and never gates."""
    try:
        if not isinstance(disk, dict):
            return None
        sus = disk_sustained(disk)
        thr = disk_threshold()
        busy = disk.get("busy_pct")
        if thr <= 0 or not _num(busy) or busy < thr:
            return sus
        if sus is not None:
            return max(sus, busy)
        qthr = _env_pos("NUCLEOS_HEAVY_DISK_QUEUE", 0.0)
        if qthr > 0:
            q = disk.get("queue")
            if not _num(q) or q < qthr:
                return None
        return busy
    except Exception:
        return None


def disk_probe(cache_dir=None, paths=(), now=None) -> dict | None:
    """The disk-pressure signal {"busy_pct", "queue", "disks", "ts"}, or None when there is none
    (never raises). Order: (1) NUCLEOS_HEAVY_FAKE_DISK, a JSON test hook, is returned as is
    (`ts` defaulted to now), uncached; (2) not Windows: None; (3) NUCLEOS_HEAVY_FAKE_PROBE set
    without a fake disk: None -- a fake RAM probe means a hermetic machine view, so broker tests
    are never gated by the real disk; (4) with `cache_dir`, a fresh `disk.json` there (age under
    NUCLEOS_HEAVY_DISK_CACHE_S, default 3; relative to `now`, default time.time()) is reused so
    concurrent waiters share one sample; (5) otherwise a PDH sample (_win_disk_sample, window
    NUCLEOS_HEAVY_DISK_WINDOW_S, default 1.0, blocking: call it OUTSIDE the broker Mutex) that is
    written to the cache atomically. `paths` pick which drives are sampled."""
    try:
        fake = os.environ.get("NUCLEOS_HEAVY_FAKE_DISK")
        if fake:
            d = json.loads(fake)
            if isinstance(d, dict):
                d.setdefault("ts", time.time())
            return d
        if os.name != "nt":
            return None
        if os.environ.get("NUCLEOS_HEAVY_FAKE_PROBE"):
            return None
        t = time.time() if now is None else now
        cache = Path(cache_dir) / "disk.json" if cache_dir else None
        if cache is not None:
            try:
                c = json.loads(cache.read_text(encoding="utf-8"))
                ts = c.get("ts") if isinstance(c, dict) else None
                if (_num(ts) and 0 <= t - ts < _env_pos("NUCLEOS_HEAVY_DISK_CACHE_S", 3.0)):
                    return c
            except Exception:
                pass
        s = _win_disk_sample(list(paths), _env_pos("NUCLEOS_HEAVY_DISK_WINDOW_S", 1.0))
        if s is not None and cache is not None:
            _record_hist(cache_dir, s, time.time())
            try:
                if _may_write(cache_dir):
                    tmp = cache.with_name(f"disk.json.{os.getpid()}.tmp")
                    tmp.write_text(json.dumps(s), encoding="utf-8")
                    os.replace(tmp, cache)
            except Exception:
                pass
        return s
    except Exception:
        return None


DEFAULT_DYNAMIC_MAX_JOBS = 12
DEFAULT_MIN_AVAIL_MB = 6144.0
# Floor of the pressure guard (suspend below it, kill at half): never above the admission floor,
# or the guard would suspend a job the broker just admitted and refuse admission while it is frozen.
DEFAULT_GUARD_FLOOR_MB = 4096.0
# RAM budgeted per job when a batch grant discounts the probe (cargo test peaks near 7 GB).
JOB_BUDGET_MB = 8192
# RAM per job when sizing the ceiling: smaller than JOB_BUDGET_MB because the live free-RAM
# floor (min_avail_mb) is what really stops admission; the ceiling only bounds a runaway.
# Recalibrated 2026-11-15 for a 64 GB / 32-thread / NVMe machine (was 8 GB per job, cap 8).
CEILING_JOB_BUDGET_MB = 6144
MIN_DYNAMIC_MAX_JOBS = 4
# Kept for importers: the settle window is now never waived (see settle_needed).
SETTLE_ALWAYS_HELD = 8


def heavy_state_dir() -> Path:
    """The heavy broker's state dir: NUCLEOS_HEAVY_DIR, else ~/.nucleos/heavy."""
    override = os.environ.get("NUCLEOS_HEAVY_DIR")
    if override:
        return Path(override)
    return Path.home() / ".nucleos" / "heavy"


CONFIG_NAME = "config.json"
_CONFIG_CACHE: dict = {}  # path -> (mtime_ns, size, parsed dict)


def read_config(directory=None) -> dict:
    """The broker-side config `directory/config.json` (default: the state dir), a JSON object.
    Re-read when its mtime/size changes (a stat per call otherwise). Missing, unreadable,
    corrupt or not an object: {} (never raises)."""
    try:
        path = Path(directory) / CONFIG_NAME if directory else heavy_state_dir() / CONFIG_NAME
        key = str(path)
        try:
            st = os.stat(path)
        except OSError:
            _CONFIG_CACHE.pop(key, None)
            return {}
        sig = (st.st_mtime_ns, st.st_size)
        hit = _CONFIG_CACHE.get(key)
        if hit and hit[0] == sig:
            return hit[1]
        try:
            data = json.loads(path.read_text(encoding="utf-8"))
        except Exception:
            data = {}
        if not isinstance(data, dict):
            data = {}
        _CONFIG_CACHE[key] = (sig, data)
        return data
    except Exception:
        return {}


def write_config(updates: dict, directory=None) -> dict:
    """Merge `updates` into config.json (a None value removes the key); atomic. Returns the
    new config. A corrupt existing file is replaced."""
    d = Path(directory) if directory else heavy_state_dir()
    cfg = dict(read_config(d))
    for k, v in updates.items():
        if v is None:
            cfg.pop(k, None)
        else:
            cfg[k] = v
    d.mkdir(parents=True, exist_ok=True)
    path = d / CONFIG_NAME
    tmp = path.with_name(f"{CONFIG_NAME}.{os.getpid()}.tmp")
    tmp.write_text(json.dumps(cfg, indent=2, sort_keys=True), encoding="utf-8")
    os.replace(tmp, path)
    _CONFIG_CACHE.pop(str(path), None)
    return cfg


def config_max_jobs(directory=None) -> int | None:
    """`max_jobs` from config.json when it is an int >= 1 (bools and garbage ignored), else None."""
    v = read_config(directory).get("max_jobs")
    if isinstance(v, int) and not isinstance(v, bool) and v >= 1:
        return v
    return None


def fixed_max_jobs(p=None) -> int:
    """The configured ceiling on held jobs. Precedence: (1) `max_jobs` in the broker's
    config.json (state dir; an int >= 1; re-read on change, so it reaches already-running
    requesters); (2) NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS (an int >= 1) verbatim; (3) the default 12,
    limited by RAM when the probe `p` carries a usable
    total: one job budgets CEILING_JOB_BUDGET_MB (6 GB), floor 4, so a 64 GB machine gets 11
    and one up to 24 GB stays at 4. Garbage or a value below 1 falls through to the next level:
    a zero ceiling would deadlock the queue."""
    cv = config_max_jobs()
    if cv is not None:
        return cv
    try:
        v = int(os.environ.get("NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS", ""))
        if v >= 1:
            return v
    except ValueError:
        pass
    total = p.get("total_mb") if isinstance(p, dict) else None
    lg = p.get("logical") if isinstance(p, dict) else None
    if _num(lg) and lg > 0:
        # Derived from the machine, no fixed 12: half the logical CPUs, bounded by RAM.
        cap = int(lg) // 2
        if _num(total) and total > 0:
            cap = min(cap, max(MIN_DYNAMIC_MAX_JOBS, round(total / CEILING_JOB_BUDGET_MB)))
        else:
            # RAM unknown: the old default stays the upper bound (only logical is known).
            cap = min(cap, DEFAULT_DYNAMIC_MAX_JOBS)
        return max(1, cap)
    if _num(total) and total > 0:
        return min(DEFAULT_DYNAMIC_MAX_JOBS,
                   max(MIN_DYNAMIC_MAX_JOBS, round(total / CEILING_JOB_BUDGET_MB)))
    return DEFAULT_DYNAMIC_MAX_JOBS


def dynamic_max_jobs(p=None) -> int:
    """Ceiling on held jobs in dynamic admission: `fixed_max_jobs`, or in mode `auto` (config
    `max_jobs_mode` / NUCLEOS_HEAVY_MAX_JOBS_MODE) the live value from a fresh headroom.json,
    never below the fixed value and never below MIN_DYNAMIC_MAX_JOBS (4). Any failure answers
    the fixed value."""
    fx = fixed_max_jobs(p)
    try:
        if auto_mode("max_jobs") == "auto":
            return max(MIN_DYNAMIC_MAX_JOBS, auto_effective("max_jobs", fx)[0])
    except Exception:
        pass
    return fx


def min_avail_mb(p) -> float:
    """Free-RAM floor for dynamic admission. NUCLEOS_HEAVY_MIN_AVAIL_MB, when a positive number,
    is used verbatim (owner override). Otherwise min(6 GB, a quarter of the machine's RAM);
    6 GB when the probe does not carry a usable total."""
    try:
        v = float(os.environ.get("NUCLEOS_HEAVY_MIN_AVAIL_MB", ""))
        if v > 0:
            return v
    except ValueError:
        pass
    total = p.get("total_mb") if isinstance(p, dict) else None
    if _num(total) and total > 0:
        return min(DEFAULT_MIN_AVAIL_MB, float(total) / 4)
    return DEFAULT_MIN_AVAIL_MB


def guard_floor_mb(p) -> float:
    """Free-RAM floor of the pressure guard. NUCLEOS_HEAVY_GUARD_FLOOR_MB, when a positive number,
    is used verbatim; otherwise min(4 GB, the admission floor). Never above the admission floor."""
    try:
        v = float(os.environ.get("NUCLEOS_HEAVY_GUARD_FLOOR_MB", ""))
        if v > 0:
            return v
    except ValueError:
        pass
    return min(DEFAULT_GUARD_FLOOR_MB, min_avail_mb(p))


def admission_mode() -> str:
    if os.environ.get("NUCLEOS_HEAVY_CAPACITY", "").strip():
        return "static"
    mode = os.environ.get("NUCLEOS_HEAVY_ADMISSION", "").strip().lower()
    if mode in ("static", "shadow", "dynamic"):
        return mode
    return "dynamic"


_K32 = None
_PREV_TIMES: tuple[float, int, int] | None = None  # (monotonic, idle, total)
# Wait between a process's first two samples; the probes need >= 0.2 s between them.
PRIME_S = 0.25


def _win_probe(logical: int) -> dict:
    global _K32, _PREV_TIMES
    import ctypes
    from ctypes import wintypes

    if _K32 is None:
        _K32 = ctypes.WinDLL("kernel32", use_last_error=True)
    k32 = _K32

    class MEMSTAT(ctypes.Structure):
        _fields_ = [
            ("dwLength", wintypes.DWORD),
            ("dwMemoryLoad", wintypes.DWORD),
            ("ullTotalPhys", ctypes.c_uint64),
            ("ullAvailPhys", ctypes.c_uint64),
            ("ullTotalPageFile", ctypes.c_uint64),
            ("ullAvailPageFile", ctypes.c_uint64),
            ("ullTotalVirtual", ctypes.c_uint64),
            ("ullAvailVirtual", ctypes.c_uint64),
            ("ullAvailExtendedVirtual", ctypes.c_uint64),
        ]

    ms = MEMSTAT()
    ms.dwLength = ctypes.sizeof(MEMSTAT)
    k32.GlobalMemoryStatusEx.argtypes = [ctypes.c_void_p]
    k32.GlobalMemoryStatusEx.restype = wintypes.BOOL
    if not k32.GlobalMemoryStatusEx(ctypes.byref(ms)):
        raise OSError("GlobalMemoryStatusEx failed")

    idle, kern, user = (wintypes.FILETIME(), wintypes.FILETIME(), wintypes.FILETIME())
    k32.GetSystemTimes.argtypes = [ctypes.c_void_p] * 3
    k32.GetSystemTimes.restype = wintypes.BOOL
    busy = None
    if k32.GetSystemTimes(ctypes.byref(idle), ctypes.byref(kern), ctypes.byref(user)):
        def ft(x) -> int:
            return (x.dwHighDateTime << 32) | x.dwLowDateTime

        i, total = ft(idle), ft(kern) + ft(user)  # kernel time includes idle
        now = time.monotonic()
        prev = _PREV_TIMES
        _PREV_TIMES = (now, i, total)
        if prev is not None and now - prev[0] >= 0.2 and total > prev[2]:
            dt, di = total - prev[2], i - prev[1]
            busy = round(logical * (dt - di) / dt, 2)
    return {
        "logical": logical,
        "total_mb": ms.ullTotalPhys / 2**20,
        "avail_mb": ms.ullAvailPhys / 2**20,
        "busy_cores": busy,
    }


_PREV_STAT: tuple[float, int, int] | None = None


def _posix_probe(logical: int) -> dict:
    global _PREV_STAT
    mem: dict[str, float] = {}
    for line in Path("/proc/meminfo").read_text().splitlines():
        k, _, v = line.partition(":")
        if k in ("MemTotal", "MemAvailable"):
            mem[k] = float(v.split()[0]) / 1024.0
    busy = None
    try:
        f = Path("/proc/stat").read_text().splitlines()[0].split()[1:]
        vals = [int(x) for x in f]
        idle = vals[3] + (vals[4] if len(vals) > 4 else 0)
        total = sum(vals[:8])
        now = time.monotonic()
        prev = _PREV_STAT
        _PREV_STAT = (now, idle, total)
        if prev is not None and now - prev[0] >= 0.2 and total > prev[2]:
            busy = round(logical * ((total - prev[2]) - (idle - prev[1])) / (total - prev[2]), 2)
    except Exception:
        busy = None
    return {
        "logical": logical,
        "total_mb": mem["MemTotal"],
        "avail_mb": mem["MemAvailable"],
        "busy_cores": busy,
    }


def probe() -> dict:
    fake = os.environ.get("NUCLEOS_HEAVY_FAKE_PROBE")
    if fake:
        return json.loads(fake)
    logical = os.cpu_count() or 1
    if os.name == "nt":
        return _win_probe(logical)
    return _posix_probe(logical)


def dynamic_probe() -> dict | None:
    """The live probe for dynamic admission, primed once when busy_cores is not yet known (the
    Windows probe needs two samples). None on any failure: the caller falls back to the static
    weight sum. Call it OUTSIDE the broker Mutex, since the priming sleeps."""
    try:
        p = probe()
        if isinstance(p, dict) and p.get("busy_cores") is None:
            time.sleep(PRIME_S)
            p = probe()
        return p if isinstance(p, dict) else None
    except Exception:
        return None


# Measured over 909 nextest suites (log.jsonl, 2026-11-28..12-06): throughput rises 6.8 -> 8.3 -> 10.9
# suites/h from 1 to 3 concurrent, then is flat at 4 (11.0/h) while p90 grows 1.6x and the test phase 2x.
# Peak RAM is ~13.5 GB per suite; admission's RAM floor (min_avail_mb) guards memory, not this cap.
# NUCLEOS_HEAVY_SUITE_CAP overrides it for a one-off burst.
DEFAULT_SUITE_CAP = 3


def is_suite_class(cls) -> bool:
    """A full test suite: an unfiltered `cargo nextest` / `cargo test` spanning several crates
    (`-p a -p b`, `--workspace`, or no scope at all). Its test phase is process/git/disk bound,
    so it costs the machine far more than the CPU probe shows. Never raises."""
    try:
        tool, sub, scope, f, _c = str(cls).split("|")[:5]
        return (tool == "cargo" and sub in ("nextest", "test") and f == "a"
                and (scope in ("ws", "-") or "+" in scope))
    except Exception:
        return False


def logical_of(p=None) -> int:
    """Logical CPUs of the probe `p`, else os.cpu_count(), else 1."""
    try:
        lg = p.get("logical") if isinstance(p, dict) else None
        if _num(lg) and lg > 0:
            return int(lg)
    except Exception:
        pass
    return os.cpu_count() or 1


def suite_cap_source(p=None) -> tuple[int, str]:
    """(fixed cap, source) with source "env" or "default". In auto mode the fixed cap is the
    floor."""
    try:
        v = int(os.environ.get("NUCLEOS_HEAVY_SUITE_CAP", ""))
        if v >= 0:
            return v, "env"
    except ValueError:
        pass
    return DEFAULT_SUITE_CAP, "default"


def suite_cap_fixed() -> int:
    """The configured suite cap (NUCLEOS_HEAVY_SUITE_CAP, default DEFAULT_SUITE_CAP; 0 = off)."""
    return suite_cap_source()[0]


def cpu_share(logical, suites_held) -> int:
    """Test threads for one full suite: the machine split by the suites held, floor 2."""
    return max(2, int(logical) // max(1, int(suites_held or 0)))


def disk_used_pct(root=None):
    """Percent used of the drive holding `root`: NUCLEOS_HEAVY_FAKE_DISK_PCT (test hook) wins,
    else shutil.disk_usage. None when it cannot be measured; never raises."""
    try:
        fake = os.environ.get("NUCLEOS_HEAVY_FAKE_DISK_PCT")
        if fake:
            return float(fake)
        import shutil
        u = shutil.disk_usage(str(root) if root else ".")
        return 100.0 * u.used / u.total if u.total else None
    except Exception:
        return None


def derived_target_slots(logical=None, root=None) -> int:
    """Default broker target slots: 6 while the pool drive (the drive holding `root`) is under
    90% used, else 5. An unmeasurable disk answers 6. `logical` is kept for callers and unused."""
    pct = disk_used_pct(root)
    return 5 if pct is not None and pct >= 90.0 else 6


def suite_cap(p=None) -> int:
    """Max concurrent full suites held: the fixed cap, or in mode `auto` (config `suite_cap_mode`
    / NUCLEOS_HEAVY_SUITE_CAP_MODE) the live value from a fresh headroom.json, never below the
    fixed cap. 0 (off) stays off. Any failure answers the fixed cap."""
    fx = suite_cap_fixed()
    if fx <= 0:
        return fx
    try:
        return auto_effective("suite_cap", fx)[0]
    except Exception:
        return fx


# Value flags of `cargo nextest` that take the next argument; without them a full suite run with
# `--profile ci` or `-j 8` reads as filtered (the value looks like a test filter).
_SUITE_VALUE_FLAGS = {"--profile", "-j", "--jobs", "--test-threads", "--retries", "--partition",
                      "--archive-file", "--cargo-profile", "--build-jobs", "--run-ignored",
                      "--message-format", "--user-config-file", "--config-file", "--target",
                      "--features", "-F", "--manifest-path", "--target-dir",
                      "--max-fail", "--final-status-level", "--status-level"}
# Boolean flags take no value, so the next token is NOT skipped (skipping it hid
# `--test-threads` after `--no-fail-fast` and made its value `10` read as a test filter).
_SUITE_BOOL_FLAGS = {"--no-fail-fast", "--cargo-quiet", "--no-capture", "--nocapture", "--release",
                     "--all-targets", "--lib", "--bins", "--tests", "--locked", "--offline",
                     "--frozen", "--include-ignored", "--ignored", "-q", "--quiet", "-v",
                     "--verbose", "--all-features", "--no-default-features"}


def is_suite_argv(argv) -> bool:
    """Whether a cargo nextest/test argv is a full suite: no test filter (a stray positional) and
    a workspace or several crates (`-p a -p b`). Value flags such as `--profile ci` are not
    filters. Never raises; False when unsure."""
    try:
        a = [str(x) for x in argv]
        i = next(k for k, x in enumerate(a) if x == "cargo" or x.endswith(("cargo", "cargo.exe")))
        rest = a[i + 1:]
        if rest and rest[0].startswith("+"):
            rest = rest[1:]
        if len(rest) < 2 or rest[0] not in ("nextest", "test"):
            return False
        if rest[0] == "nextest" and rest[1] == "run":
            rest = rest[1:]
        crates, ws, k = 0, False, 1
        while k < len(rest):
            x = rest[k]
            if x == "--":
                break
            if x in ("-p", "--package"):
                crates += 1
                k += 2
                continue
            if x.startswith("--package=") or (x.startswith("-p") and len(x) > 2):
                crates += 1
            elif x == "--workspace" or x == "--all":
                ws = True
            elif x in _SUITE_BOOL_FLAGS:
                pass
            elif x in _SUITE_VALUE_FLAGS:
                k += 2
                continue
            elif not x.startswith("-"):
                return False  # a test filter
            k += 1
        return ws or crates >= 2 or crates == 0
    except Exception:
        return False


def held_suites(held_recs) -> int:
    """How many held records (rec dicts or (Path, rec) tuples) are full suites, whatever their
    weight: the weight drops to 1 after the compile, the test phase is what this counts. A record
    counts when its class says suite or its argv does (a nextest-only value flag such as
    `--profile ci` once made the classifier call a full suite filtered, so it went uncounted)."""
    n = 0
    for item in held_recs or []:
        rec = item[1] if isinstance(item, tuple) else item
        if isinstance(rec, dict) and (is_suite_class(rec.get("cls"))
                                      or (rec.get("filtered") is not True
                                          and is_suite_argv(rec.get("argv") or []))):
            n += 1
    return n


def dynamic_fit(n_held: int, p: dict | None, since_admit_s: float, ceiling: int,
                static_fit: bool, disk: dict | None = None,
                held_pred_cores: float = 0.0, head_cls: str | None = None,
                suites_held: int = 0, reserved_mb: float = 0.0,
                head_pred_mem_mb: float | None = None,
                head_pred_cores: float | None = None,
                suspended: bool = False, vip: bool = False) -> tuple[bool, dict]:
    """Dynamic admission decision for the head of the queue. Returns (ok, adm); `adm` is the
    record kept with the admission (it is meaningful on a denial too, the caller ignores it).

    Nothing held: admitted ("alone"). Otherwise, a saturated disk (`disk`, see disk_saturated)
    holds the head with rule "disk" and an extra `disk_busy_pct` key in `adm`; this check comes
    before the probe check, so a disk hold beats the static fallback. Unreadable probe: the static weight-sum decision stands
    ("static_fallback"). Otherwise the held COUNT must be under `ceiling` (the caller passes
    dynamic_max_jobs()) and the probe must show room: free RAM, idle cores (skipped when busy_cores is unknown) and, only when that room is
    close to the floors, a settle window since the last admission, always (see settle_needed).
    What admitted jobs will still consume is reserved: RAM must satisfy
    `avail - reserved_mb - head_pred_mem_mb >= floor` (`reserved_mb` is held_reserved_mb) and the
    idle cores, net of `held_pred_cores` (the pending cores, see held_pred_cores), must reach
    MIN_IDLE_CORES. `adm` also carries `busy_cores`, `held_pred`,
    `held_pending`, `reserved_mb`, `idle_eff` and `why`: the list of failing conditions ("ram",
    "idle", "settle", "ceiling", "disk"), all evaluated, empty when admitted, alone or on the
    static fallback. While any held job is suspended by the pressure guard (`suspended`, the
    caller reads it off the held records) nothing is admitted, a bypass included: rule and
    reason "suspended". A `vip` head (prio -1) gets one reserved slot above `ceiling` and skips
    the disk and suite-cap rules; RAM, idle cores and settle still apply."""
    avail = None
    idle = None
    usable = isinstance(p, dict)
    if usable:
        a = p.get("avail_mb")
        if _num(a):
            avail = float(a)
        else:
            usable = False
        b = p.get("busy_cores")
        lg = p.get("logical")
        if usable and _num(b) and _num(lg):
            # Held jobs still compiling have not ramped up: the probe shows their room as idle.
            # Subtract their pending predicted cores on top of what the machine shows busy:
            # idle = logical - busy - held_pending.
            idle = effective_idle(lg, b, float(held_pred_cores or 0.0))

    why: list[str] = []

    def adm(rule: str) -> dict:
        pb = p.get("busy_cores") if isinstance(p, dict) else None
        return {
            "mode": "dynamic", "rule": rule,
            "avail_mb": round(avail) if avail is not None else None,
            "idle_cores": round(idle, 1) if idle is not None else None,
            "held_n": n_held,
            "busy_cores": pb,
            "held_pred": round(float(held_pred_cores or 0.0), 1),
            "held_pending": round(float(held_pred_cores or 0.0), 1),
            "reserved_mb": round(float(reserved_mb or 0.0)),
            "idle_eff": round(idle, 1) if idle is not None else None,
            "why": list(why),
        }

    if n_held <= 0:
        return True, adm("alone")
    if suspended:
        why.append("suspended")
        return False, adm("suspended")
    busy = None if vip else disk_saturated(disk)
    if busy is not None:
        why.append("disk")
        return False, {**adm("disk"), "disk_busy_pct": busy}
    # Per-class cap, checked before the probe (it is a count, so it also holds on the static
    # fallback): a full suite's test phase is not CPU-bound and the idle probe cannot see it.
    # It never exceeds the held-jobs ceiling, so NUCLEOS_HEAVY_DYNAMIC_MAX_JOBS still bounds it.
    try:
        scap = min(suite_cap(p), int(ceiling))
        if not vip and scap > 0 and is_suite_class(head_cls) and suites_held >= scap:
            why.append("suite_cap")
            return False, {**adm("suite_cap"), "suites_held": suites_held, "suite_cap": scap}
    except Exception:
        why.clear()
    if not usable:
        return bool(static_fit), adm("static_fallback")
    # Evaluate every condition (no early return) so a denial lists all of its reasons.
    head_mem = float(head_pred_mem_mb) if _num(head_pred_mem_mb) else 0.0
    if avail - float(reserved_mb or 0.0) - head_mem < min_avail_mb(p):
        why.append("ram")
    need_idle = _env_pos("NUCLEOS_HEAVY_MIN_IDLE_CORES", 1.0)
    # head_pred_cores is kept for compatibility; the head needs only MIN_IDLE idle cores now that
    # the pressure guard backs admission.
    if idle is not None and idle < need_idle:
        why.append("idle")
    if since_admit_s < settle_window(avail, idle, p, n_held):
        why.append("settle")
    if n_held >= int(ceiling) + (1 if vip else 0):
        why.append("ceiling")
    return not why, adm("room")


# ------------------------------------------------------------------------------------------------
# Auto capacity limits (spec 2026-11-28-limites-auto-capacidade-design, broker side).
# A number in mode `auto` floats between its fixed value (the floor) and a hardware ceiling H,
# following the live slack f. Any failure answers the fixed value. The pure functions below are
# shared BY CONTRACT with the Rust daemon through core/tests/vectors/capacity_auto.json (read by
# both test suites):
#   auto_rnd(x)            floor(x + 0.5) (half rounds up, no banker's rounding)
#   auto_h_suite_cap       max(1, min(logical // 4, total_mb // 8192))
#   auto_h_max_jobs        max(1, min(logical, rnd(total_mb / 6144)))   (H of TARGET_SLOTS too)
#   auto_slack             f = min(free RAM, idle cores, 1 - disk busy); 0 if disk queue is high
#   auto_target            max(fixed, min(H, rnd(H * ema)))
#   auto_step              EMA(tau); rise one step per interval only if f stayed above rise_f the
#                          whole interval; fall one step per tick with f below fall_f; hold in
#                          between (hysteresis); value in [fixed, max(fixed, H)]; bad f => fixed.
# ------------------------------------------------------------------------------------------------
AUTO_HEADROOM_NAME = "headroom.json"
AUTO_STATE_NAME = "auto.json"
AUTO_STALE_S = 30.0  # a snapshot older than this is unreadable: every number is fixed
AUTO_TAU_S = 90.0  # EMA time constant (window ~60-120 s)
AUTO_RISE_INTERVAL_S = 30.0
AUTO_RISE_F = 0.5
AUTO_FALL_F = 0.3
AUTO_NUMBERS = ("suite_cap", "max_jobs", "target_slots")
AUTO_QUEUE_LIMIT = 4.0
AUTO_WRITE_REF_MB = 500.0


def auto_rnd(x: float) -> int:
    return int(math.floor(x + 0.5))


def _aok(v) -> bool:
    return isinstance(v, (int, float)) and not isinstance(v, bool) and math.isfinite(v)


def _a01(x: float) -> float:
    return 0.0 if x < 0 else 1.0 if x > 1 else float(x)


def auto_h_suite_cap(logical, total_mb) -> int:
    try:
        return max(1, min(int(logical) // 4, int(total_mb) // 8192))
    except Exception:
        return 1


def auto_h_max_jobs(logical, total_mb) -> int:
    try:
        return max(1, min(int(logical), auto_rnd(float(total_mb) / 6144.0)))
    except Exception:
        return 1


def auto_slack(p, disk=None, queue_limit: float = AUTO_QUEUE_LIMIT) -> float | None:
    """The live slack f in [0, 1], or None when RAM or cores are unreadable. Free RAM is
    avail/(total/2), idle cores (logical - busy)/logical, disk 1 - busy_pct/100 (skipped without
    a disk signal). A disk queue above `queue_limit` forces 0."""
    try:
        total, avail = p.get("total_mb"), p.get("avail_mb")
        lg, busy = p.get("logical"), p.get("busy_cores")
        if not (_aok(total) and total > 0 and _aok(avail) and _aok(lg) and lg > 0 and _aok(busy)):
            return None
        parts = [_a01(avail / (total / 2.0)), _a01((lg - busy) / lg)]
        if isinstance(disk, dict):
            b, q = disk.get("busy_pct"), disk.get("queue")
            if _aok(q) and queue_limit > 0 and q > queue_limit:
                return 0.0
            if _aok(b):
                parts.append(_a01(1.0 - b / 100.0))
        return min(parts)
    except Exception:
        return None


def auto_suite_slack(f, disk=None, write_ref_mb: float = AUTO_WRITE_REF_MB):
    """f for suite_cap: also bounded by write pressure, 1 - write_mb/ref (MB/s written)."""
    if f is None or not isinstance(disk, dict):
        return f
    w = disk.get("write_mb")
    if _aok(w) and write_ref_mb > 0:
        return min(f, _a01(1.0 - w / write_ref_mb))
    return f


def auto_target(fixed: int, h: int, ema: float) -> int:
    return max(int(fixed), min(int(h), auto_rnd(h * ema)))


def auto_new_state(fixed: int) -> dict:
    return {"value": int(fixed), "ema": None, "t": None, "calm_since": None,
            "last_change": None, "reason": "start"}


def auto_step(state, p: dict, t: float, f) -> dict:
    """Advance one tick; returns a NEW state {value, ema, t, calm_since, last_change, reason}.
    `p`: fixed, H, optional tau_s, rise_interval_s, rise_f, fall_f."""
    fixed = int(p["fixed"])
    top = max(fixed, int(p["H"]))
    tau = float(p.get("tau_s", AUTO_TAU_S))
    ivl = float(p.get("rise_interval_s", AUTO_RISE_INTERVAL_S))
    rise_f = float(p.get("rise_f", AUTO_RISE_F))
    fall_f = float(p.get("fall_f", AUTO_FALL_F))
    if not _aok(f) or not _aok(t):
        return {**auto_new_state(fixed), "reason": "fallback: unreadable"}
    st = state if isinstance(state, dict) else auto_new_state(fixed)
    f = _a01(f)
    try:
        value = min(top, max(fixed, int(st.get("value", fixed))))
    except (TypeError, ValueError):
        value = fixed
    last_t, ema = st.get("t"), st.get("ema")
    if not (_aok(ema) and _aok(last_t)) or t < last_t:
        ema = f
    else:
        ema = ema + (1.0 - math.exp(-(t - last_t) / tau)) * (f - ema)
    calm = st.get("calm_since")
    reason, last_change = st.get("reason", "hold"), st.get("last_change")
    if f < fall_f:
        calm = None
        if value > fixed:
            value, reason, last_change = value - 1, f"down: f={f:.2f}<{fall_f}", t
        else:
            reason = "hold: at floor"
    elif f > rise_f:
        if not _aok(calm):
            calm = t
        goal = auto_target(fixed, top, ema)
        if t - calm >= ivl and value < goal:
            value, calm, reason, last_change = value + 1, t, f"up: f>{rise_f} for {ivl:.0f}s", t
        elif value >= goal:
            reason = "hold: at target"
    else:
        calm = None
        reason = "hold: band"
    return {"value": value, "ema": ema, "t": t, "calm_since": calm,
            "last_change": last_change, "reason": reason}


def _a_atomic(path: Path, data: dict) -> None:
    if not _may_write(path.parent):
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_name(f"{path.name}.{os.getpid()}.tmp")
    tmp.write_text(json.dumps(data, indent=1, sort_keys=True), encoding="utf-8")
    os.replace(tmp, path)


def _a_read(path: Path):
    try:
        d = json.loads(path.read_text(encoding="utf-8"))
        return d if isinstance(d, dict) else None
    except Exception:
        return None


def auto_mode(name: str, cfg: dict | None = None) -> str:
    """`fixed` or `auto` for suite_cap / max_jobs / target_slots / cap_max: config.json
    `<name>_mode` wins, then env NUCLEOS_HEAVY_<NAME>_MODE, else `fixed`. Anything else: fixed."""
    if cfg is None:
        cfg = read_config()
    v = cfg.get(f"{name}_mode")
    if v not in ("fixed", "auto"):
        v = os.environ.get(f"NUCLEOS_HEAVY_{name.upper()}_MODE", "").strip().lower()
    return v if v in ("fixed", "auto") else "fixed"


def auto_read_headroom(directory=None, now: float | None = None) -> dict | None:
    """The snapshot when present, parseable and fresh (ts within AUTO_STALE_S), else None."""
    try:
        d = _a_read((Path(directory) if directory else heavy_state_dir()) / AUTO_HEADROOM_NAME)
        t = time.time() if now is None else now
        if d and _aok(d.get("ts")) and -1.0 <= t - d["ts"] <= AUTO_STALE_S:
            return d
    except Exception:
        pass
    return None


def auto_effective(name: str, fixed: int, directory=None, now: float | None = None) -> tuple[int, dict]:
    """(value, info) of one auto number: `fixed` unless its mode is auto AND a fresh readable
    snapshot carries `ceiling_<name>`; never below `fixed`. info: mode, fixed, H, f,
    last_change, reason (for `heavy.py status`)."""
    m = auto_mode(name)
    info = {"mode": m, "fixed": fixed, "H": None, "f": None, "last_change": None,
            "reason": "fixed mode" if m == "fixed" else "fallback: no fresh snapshot"}
    if m != "auto":
        return fixed, info
    try:
        snap = auto_read_headroom(directory, now)
        c = snap.get(f"ceiling_{name}") if snap else None
        if not (_aok(c) and c >= 1):
            return fixed, info
        meta = (snap.get("auto") or {}).get(name) or {}
        info.update(H=meta.get("H"), f=meta.get("f"), last_change=meta.get("last_change"),
                    reason=meta.get("reason") or "snapshot")
        return max(int(fixed), int(c)), info
    except Exception:
        return fixed, info


def auto_fixed_values(p=None) -> dict:
    """The fixed (floor) value of every auto number."""
    try:
        slots = max(1, int(os.environ.get("NUCLEOS_HEAVY_TARGET_SLOTS") or 4))
    except ValueError:
        slots = 4
    return {"suite_cap": max(1, suite_cap_fixed()), "max_jobs": max(MIN_DYNAMIC_MAX_JOBS,
            fixed_max_jobs(p)), "target_slots": slots}


def auto_tick(directory, p, disk, fixed: dict | None = None, now: float | None = None):
    """One broker sample: advance the three controllers (state in auto.json), write headroom.json
    atomically and return it. None, nothing written, when the probe is unreadable: the old
    snapshot goes stale and every number is fixed. Never raises."""
    try:
        d = Path(directory) if directory else heavy_state_dir()
        t = time.time() if now is None else now
        try:
            qlim = float(os.environ.get("NUCLEOS_HEAVY_AUTO_DISK_QUEUE", AUTO_QUEUE_LIMIT))
        except ValueError:
            qlim = AUTO_QUEUE_LIMIT
        f = auto_slack(p, disk, qlim)
        if f is None:
            return None
        fixed = fixed or auto_fixed_values(p)
        lg, total = p["logical"], p["total_mb"]
        hs = {"suite_cap": auto_h_suite_cap(lg, total), "max_jobs": auto_h_max_jobs(lg, total)}
        hs["target_slots"] = hs["max_jobs"]
        fs = {"suite_cap": auto_suite_slack(f, disk), "max_jobs": f, "target_slots": f}
        old = (_a_read(d / AUTO_STATE_NAME) or {}).get("numbers") or {}
        new, meta = {}, {}
        for n in AUTO_NUMBERS:
            fx = max(1, int(fixed.get(n) or 1))
            st = auto_step(old.get(n), {"fixed": fx, "H": hs[n]}, t, fs[n])
            new[n] = st
            meta[n] = {"H": hs[n], "f": round(fs[n], 3), "fixed": fx,
                       "last_change": st["last_change"], "reason": st["reason"]}
        _a_atomic(d / AUTO_STATE_NAME, {"v": 1, "numbers": new})
        dk = disk if isinstance(disk, dict) else {}
        snap = {
            "v": 1, "ts": t,
            "ram_avail_gb": round(float(p["avail_mb"]) / 1024.0, 2),
            "ram_total_gb": round(float(total) / 1024.0, 2),
            "logical": lg,
            "idle_cores": round(max(0.0, float(lg) - float(p["busy_cores"])), 1),
            "disk_busy_pct": dk.get("busy_pct"), "disk_queue": dk.get("queue"),
            "write_mb": dk.get("write_mb"),
            "f": round(f, 3), "auto": meta,
            **{f"ceiling_{n}": new[n]["value"] for n in AUTO_NUMBERS},
        }
        _a_atomic(d / AUTO_HEADROOM_NAME, snap)
        return snap
    except Exception:
        return None


def any_suspended(held_recs) -> bool:
    """Whether some held record (rec dicts or (Path, rec) tuples) carries a `suspended` epoch:
    the pressure guard froze that job. Never raises."""
    try:
        for item in held_recs or []:
            rec = item[1] if isinstance(item, tuple) else item
            if isinstance(rec, dict) and rec.get("suspended"):
                return True
    except Exception:
        pass
    return False


def held_pred_cores(held_recs, now: float | None = None) -> float:
    """Pending cores of the held jobs: what they are predicted to use and have not shown yet.
    Items are rec dicts or (Path, rec) tuples. Every rec with a numeric `pred_cores` counts
    FACTOR * pred_cores (FACTOR defaults to 0.5, whatever the weight), fading linearly to 0
    over RAMP_S seconds since `admitted_at` (for a tuple without it, the lock file's mtime).
    The probe's busy cores are added to this, not max()-ed with it. Never raises."""
    try:
        factor = _env_pos("NUCLEOS_HEAVY_PRED_CORES_FACTOR", 0.5)
        ramp = _env_pos("NUCLEOS_HEAVY_RAMP_S", 120.0)
        t = time.time() if now is None else now
        total = 0.0
        for item in held_recs or []:
            path = None
            rec = item
            if isinstance(item, tuple):
                path, rec = item[0], item[1]
            if not isinstance(rec, dict):
                continue
            pred = rec.get("pred_cores")
            if not _num(pred):
                continue
            at = rec.get("admitted_at")
            if _num(at):
                age = t - float(at)
            elif path is not None:
                try:
                    age = t - os.stat(path).st_mtime
                except (OSError, TypeError, ValueError):
                    age = 0.0
            else:
                age = 0.0
            total += factor * float(pred) * min(1.0, max(0.0, 1.0 - age / ramp))
        return total
    except Exception:
        return 0.0


def held_reserved_mb(held_recs, now: float | None = None) -> float:
    """RAM the held jobs are still to take: sum over them of max(0, pred_mem_mb -
    peak_mb_so_far), but ONLY while the record's weight is > 1 (the compile phase) and it was
    admitted less than RESERVE_S ago (NUCLEOS_HEAVY_RESERVE_S, default 60; 0 disables the
    reservation). Past that, or at weight 1, it reserves 0. The admission time is `admitted_at`,
    else the lock file's mtime (tuples). `peak_mb_so_far` is what each running wrapper writes into
    its held record; a missing one counts as 0 observed. Items are rec dicts or (Path, rec)
    tuples. Never raises."""
    try:
        try:
            reserve_s = float(os.environ.get("NUCLEOS_HEAVY_RESERVE_S", ""))
            if reserve_s < 0:
                reserve_s = 60.0
        except ValueError:
            reserve_s = 60.0
        if reserve_s <= 0:
            return 0.0
        t = time.time() if now is None else now
        total = 0.0
        for item in held_recs or []:
            path = None
            rec = item
            if isinstance(item, tuple):
                path, rec = item[0], item[1]
            if not isinstance(rec, dict) or not _num(rec.get("pred_mem_mb")):
                continue
            if int(rec.get("weight") or 1) <= 1:
                continue
            at = rec.get("admitted_at")
            if _num(at):
                age = t - float(at)
            elif path is not None:
                try:
                    age = t - os.stat(path).st_mtime
                except (OSError, TypeError, ValueError):
                    age = 0.0
            else:
                age = 0.0
            if age >= reserve_s:
                continue
            seen = rec.get("peak_mb_so_far")
            seen = float(seen) if _num(seen) else 0.0
            total += max(0.0, float(rec["pred_mem_mb"]) - seen)
        return total
    except Exception:
        return 0.0


def effective_idle(logical, busy, held_pred) -> float | None:
    """Idle cores net of the held jobs' pending predicted cores:
    logical - busy - held_pred. None when busy or logical is not numeric. Not clamped."""
    if not _num(busy) or not _num(logical):
        return None
    return float(logical) - float(busy) - float(held_pred or 0.0)


SETTLE_FULL_S = 8.0
SETTLE_FLOOR_S = 3.0
SETTLE_FULL_HEADROOM = 0.5   # headroom from which the window sits on its floor
SETTLE_RAM_SPAN_JOBS = 4     # job budgets above the floor that count as full RAM headroom


def settle_window(avail_mb, idle_cores, p=None, n_held: int = 0) -> float:
    """The settle window in seconds. NUCLEOS_HEAVY_SETTLE_S, when a number >= 0, is used verbatim
    (0 = off). Otherwise 8 s with no headroom, shrinking linearly to a 3 s floor at 0.5 headroom,
    where headroom is the narrower of the idle-core share of the machine and the free RAM above
    the floor over SETTLE_RAM_SPAN_JOBS job budgets. An unknown figure is no headroom. `n_held`
    is accepted for callers that pass it. Never raises."""
    try:
        v = float(os.environ.get("NUCLEOS_HEAVY_SETTLE_S", ""))
        if v >= 0:
            return v
    except ValueError:
        pass
    try:
        heads = []
        if _num(idle_cores):
            heads.append(max(0.0, float(idle_cores)) / max(1, logical_of(p)))
        if _num(avail_mb):
            span = SETTLE_RAM_SPAN_JOBS * CEILING_JOB_BUDGET_MB
            heads.append(max(0.0, float(avail_mb) - min_avail_mb(p)) / span)
        h = min(heads) if heads else 0.0
        frac = min(1.0, max(0.0, h) / SETTLE_FULL_HEADROOM)
        return SETTLE_FULL_S - (SETTLE_FULL_S - SETTLE_FLOOR_S) * frac
    except Exception:
        return SETTLE_FULL_S


def settle_needed(avail_mb: float, idle_cores: float | None, p: dict | None) -> bool:
    """Whether the settle window applies: whenever it is above 0 (see settle_window). A job
    admitted a moment ago has not ramped up, so the probe still shows the room it is about to
    take, however much is free (2026-11-29: 8 jobs admitted in 22 s emptied a 64 GB machine);
    NUCLEOS_HEAVY_SETTLE_S=0 turns it off."""
    return settle_window(avail_mb, idle_cores, p) > 0


def budget(p: dict) -> tuple[float, float, float]:
    total = float(p.get("total_mb") or 0)
    reserve_cpu = _env_pos("NUCLEOS_HEAVY_RESERVE_CPU", 2.0)
    reserve_mem = _env_pos("NUCLEOS_HEAVY_RESERVE_MEM_MB", max(3072.0, 0.2 * total))
    return (float(p.get("logical") or 1) - reserve_cpu, total - reserve_mem, reserve_mem)


def fits(held_recs: list[dict], head_rec: dict, p: dict, costs: dict) -> tuple[bool, dict]:
    def pred_of(r: dict) -> tuple[float, float]:
        if _num(r.get("pred_cores")) and _num(r.get("pred_mem_mb")):
            return (r["pred_cores"], r["pred_mem_mb"])
        return predict(costs, r.get("cls") or "", int(r.get("weight") or 1))

    b_cpu, b_mem, reserve_mem = budget(p)
    total = float(p.get("total_mb") or 0)
    avail = float(p.get("avail_mb") or 0)
    busy = p.get("busy_cores")
    preds = [pred_of(r) for r in held_recs]
    sum_c = sum(c for c, _ in preds)
    sum_m = sum(m for _, m in preds)
    head_c, head_m = pred_of(head_rec)
    ext_c = max(0.0, busy - sum_c) if _num(busy) else 0.0
    ext_m = max(0.0, (total - avail) - sum_m)
    need_c = sum_c + head_c + ext_c
    need_m = sum_m + head_m + ext_m
    if not held_recs:
        ok, rule = True, "alone"
    elif avail < reserve_mem:
        ok, rule = False, "mem_guard"
    else:
        ok, rule = (need_c <= b_cpu and need_m <= b_mem), "budget"
    detail = {
        "rule": rule,
        "need_cpu": round(need_c, 1),
        "b_cpu": round(b_cpu, 1),
        "need_mem_mb": round(need_m, 1),
        "b_mem_mb": round(b_mem, 1),
        "busy_cores": round(busy, 1) if _num(busy) else None,
        "avail_mb": round(avail, 1),
    }
    return ok, detail


# ------------------------------------------------------------------------------------------------
# Tree lanes (spec 2026-12-19-faixas-de-arvore-no-broker-design, D1/D2/D5/D8).
# One pure function gives the number of lanes and the weight each one reserves. It is shared BY
# CONTRACT with the Rust daemon (core/src/execution/lanes.rs) through
# core/tests/vectors/lanes.json (read by both test suites):
#   C_f   = max(0, capacity - vip_weight)     VIP/postgate weight comes out first
#   L     = lane_weight (LANE_WEIGHT_DEFAULT when absent or unusable)
# The broker configures TREE_LANE_WEIGHT, not the function's default: one unit per lane, so
# capacity 4 gives four lanes. It reaches the daemon through `lane_weight` in lanes.json. An
# ordinary job (LANE_WEIGHT_DEFAULT units) is heavier than such a lane and still runs: see
# heavy_lane_admit.Lanes.classify.
#   L_ef  = min(L, C_f)
#   N     = max(1, floor(C_f / L_ef))         C_f < 1 => N = 1, L_ef = 1: never zero lanes
# `mode` says where lane_weight came from. `fixed` (and anything unknown): the configured size, a
# value below 1 meaning the default. `auto` and `shadow`: the predicted L_dyn, clamped to
# [1, capacity]. The function never chooses which pair is used: a broker in shadow takes the
# deciding pair from `fixed` and the logged one from `shadow`.
# `headroom` is accepted and changes nothing: `capacity` is already the effective capacity(),
# which carries the measured slack, and applying it again would count the same pressure twice.
# The result only sizes NEW admissions (lane_admits): a capacity drop never evicts an active tree.
# ------------------------------------------------------------------------------------------------
LANE_WEIGHT_DEFAULT = 2
TREE_LANE_WEIGHT = 1
LANE_DYNAMIC_MODES = ("auto", "shadow")


def _lane_int(v, default):
    return v if isinstance(v, int) and not isinstance(v, bool) else default


def lane_count(capacity, lane_weight=LANE_WEIGHT_DEFAULT, vip_weight=0, mode="fixed",
               headroom=None) -> tuple[int, int]:
    """(lane count N, effective lane weight L_ef); both at least 1. Never raises."""
    cap = max(0, _lane_int(capacity, 0))
    c_f = max(0, cap - max(0, _lane_int(vip_weight, 0)))
    weight = _lane_int(lane_weight, None)
    if weight is None:
        weight = LANE_WEIGHT_DEFAULT
    elif mode in LANE_DYNAMIC_MODES:
        weight = max(1, min(weight, cap))
    elif weight < 1:
        weight = LANE_WEIGHT_DEFAULT
    if c_f < 1:
        return 1, 1
    l_ef = min(weight, c_f)
    return max(1, c_f // l_ef), l_ef


def lane_admits(active: int, lanes: int) -> bool:
    """Whether one more tree may take a lane. Trees already active are never counted out."""
    return active < lanes


# ----------------------------------------------------------------------------- jsonl


def append_jsonl(path: Path, row: dict) -> None:
    try:
        path = Path(path)
        path.parent.mkdir(parents=True, exist_ok=True)
        data = (json.dumps(row) + "\n").encode("utf-8")
        fd = os.open(str(path), os.O_WRONLY | os.O_APPEND | os.O_CREAT | getattr(os, "O_BINARY", 0), 0o666)
        try:
            os.write(fd, data)
        finally:
            os.close(fd)
    except Exception:
        return


def read_jsonl(path: Path, since: str | None = None) -> list[dict]:
    rows: list[dict] = []
    try:
        path = Path(path)
        if not path.exists():
            return rows
        for line in path.read_text(encoding="utf-8").splitlines():
            try:
                row = json.loads(line)
            except ValueError:
                continue
            if not isinstance(row, dict):
                continue
            if since and str(row.get("ts", ""))[:10] < since:
                continue
            rows.append(row)
    except Exception:
        pass
    return rows


# ----------------------------------------------------------------------------- shadow


class Shadow:
    """Watches one queued request's admission and records where the cost model would differ."""

    def __init__(self, rec: dict, directory) -> None:
        self.p = None
        self.rec = rec
        self.directory = directory
        self.costs: dict = {}
        self.t_head: float | None = None
        self.head_polls = 0
        self.disagree_polls = 0
        self.first_disagreement = None
        self.shadow_fit_at: float | None = None
        self.static_fit_at: float | None = None
        self.primed = False
        try:
            self.costs = load_costs(Path(directory))
        except Exception:
            self.costs = {}

    def tick(self) -> None:
        try:
            self.p = probe()
            if self.p.get("busy_cores") is None and not self.primed:
                # busy_cores is a difference of two samples, and a fresh process has only
                # one: without a second, the first fits() counted no outside CPU at all.
                self.primed = True
                time.sleep(PRIME_S)
                self.p = probe()
        except Exception:
            self.p = None

    def observe(self, held_recs: list[dict], static_fit: bool) -> None:
        try:
            if self.p is None:
                return
            now = time.monotonic()
            if self.t_head is None:
                self.t_head = now
            self.head_polls += 1
            ok, d = fits(held_recs, self.rec, self.p, self.costs)
            if ok and self.shadow_fit_at is None:
                self.shadow_fit_at = now
            if static_fit and self.static_fit_at is None:
                self.static_fit_at = now
            if bool(ok) != bool(static_fit):
                self.disagree_polls += 1
                if self.first_disagreement is None:
                    self.first_disagreement = dict(d, static=bool(static_fit), shadow=bool(ok))
        except Exception:
            return

    def finish(self, admitted: bool) -> None:
        try:
            if self.head_polls == 0:
                return
            t0 = self.t_head or 0.0

            def wait(at):
                return None if at is None else round(at - t0, 3)

            rec = self.rec
            if not _may_write(self.directory):
                return
            append_jsonl(Path(self.directory) / "admission.jsonl", {
                "v": 1,
                "ts": time.strftime("%Y-%m-%dT%H:%M:%S%z"),
                "pid": os.getpid(),
                "cls": rec.get("cls"),
                "weight": rec.get("weight"),
                "pred_cores": rec.get("pred_cores"),
                "pred_mem_mb": rec.get("pred_mem_mb"),
                "admitted": admitted,
                "head_polls": self.head_polls,
                "disagree_polls": self.disagree_polls,
                "agree": self.disagree_polls == 0,
                "static_wait_s": wait(self.static_fit_at),
                "shadow_wait_s": wait(self.shadow_fit_at),
                "first_disagreement": self.first_disagreement,
            })
        except Exception:
            return


# ----------------------------------------------------------------------------- report


def _median_err(pairs: list[tuple[float, float]]) -> float | None:
    return statistics.median(abs(a - b) for a, b in pairs) if pairs else None


def report_lines(rows: list[dict], adm_rows: list[dict]) -> list[str]:
    out = ["admission (shadow)"]
    adm = [r for r in adm_rows if isinstance(r, dict)]
    if not adm:
        out.append("  no shadow decisions")
    else:
        agree = sum(1 for r in adm if r.get("agree"))
        out.append(f"  decisions: {len(adm)}  agreement: {100 * agree / len(adm):.0f}%")
        per: dict[str, list[int]] = {}
        for r in adm:
            c = per.setdefault(str(r.get("cls")), [0, 0])
            c[1] += 1
            if not r.get("agree"):
                c[0] += 1
        for cls in sorted(per):
            if per[cls][0]:
                out.append(f"  {cls}: {per[cls][0]}/{per[cls][1]} differ")
    out.append("cost classes (prediction error)")
    by: dict[str, list[dict]] = {}
    for r in rows:
        if isinstance(r, dict) and isinstance(r.get("cls"), str):
            by.setdefault(r["cls"], []).append(r)
    if not by:
        out.append("  no measured runs")
    for cls in sorted(by):
        grp = by[cls]
        cs = [r["cores_p90"] for r in grp if _num(r.get("cores_p90"))]
        ms = [r["peak_mem_mb"] for r in grp if _num(r.get("peak_mem_mb"))]
        ec = _median_err([(r["pred_cores"], r["cores_p90"]) for r in grp
                          if _num(r.get("pred_cores")) and _num(r.get("cores_p90"))])
        em = _median_err([(r["pred_mem_mb"], r["peak_mem_mb"]) for r in grp
                          if _num(r.get("pred_mem_mb")) and _num(r.get("peak_mem_mb"))])

        def f(v, spec):
            return "-" if v is None else format(v, spec)

        out.append(
            f"  {cls}: n={len(grp)} cores_p90={f(_p90(cs) if cs else None, '.1f')} "
            f"err_cores={f(ec, '.1f')} mem_mb={f(_p90(ms) if ms else None, '.0f')} "
            f"err_mem_mb={f(em, '.0f')}"
        )
    return out
