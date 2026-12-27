#!/usr/bin/env python3
"""Pre-push gates: run the CI jobs a change affects, locally, and remember the verdict per (sha, job).

Nothing here re-decides what CI decides:
  * the job list is parsed from .github/workflows/ci.yml (every job whose step runs
    `scripts/gates.sh <target>`), never copied;
  * "which jobs does this change affect" is `scripts/gate-diff.sh --dry-run` against origin/master,
    the same selection the diff-aware gate uses (ci.yml's own `plan` job only picks the OS list);
  * each job runs `bash scripts/gates.sh <target>`, which already goes through the heavy.py broker
    and its result cache;
  * a red is retried once when it is a load flake by the rule gates.sh already uses: its own
    classifier functions are extracted from gates.sh and run on the captured output, not re-written;
  * these are dev gates, so jobs run the fast test tier (NUCLEOS_GATE_TIER=fast, see
    .config/nextest.toml) and each remembered verdict records the tier it was earned on.

CLI (JSON on stdout; one-line progress events as JSON lines on stderr):
  push_gates.py plan   --sha S [--worktree DIR] [--base origin/master]
  push_gates.py verify --sha S --worktree DIR --state-dir D [--base origin/master] [--force]

Exit code of `verify`: 0 all green, 1 a job is red, 75 a job never ran (broker queue timeout).
"""
from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import time
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
CI_YML = ".github/workflows/ci.yml"
GATE_DIFF = "scripts/gate-diff.sh"
GATES_SH = "scripts/gates.sh"
TAIL_LINES = 40
TAIL_BYTES = 4096
# Names of the gates.sh functions that decide "this red says nothing about the source".
FLAKE_FUNCS = ("vitest_only_start_timeouts", "nextest_only_spawn_enoent", "cargo_only_sccache_transport")
EXIT_QUEUE_TIMEOUT = 75
_GIT_BASH = r"C:\Program Files\Git\bin\bash.exe"


def bash_exe() -> str:
    """Git bash on Windows (never WSL's bash.exe from System32), plain bash elsewhere."""
    if os.name == "nt":
        if os.path.exists(_GIT_BASH):
            return _GIT_BASH
        for cand in (r"C:\Program Files (x86)\Git\bin\bash.exe",):
            if os.path.exists(cand):
                return cand
        raise RuntimeError("Git bash not found; refusing to fall back to WSL bash")
    return shutil.which("bash") or "bash"


# --- ci.yml: the job list -------------------------------------------------------------------------

_JOB_KEY = re.compile(r"^  ([A-Za-z0-9_-]+):\s*$")
_GATE_CALL = re.compile(r"scripts/gates\.sh\s+([A-Za-z0-9_-]+)")


def parse_ci_jobs(text: str) -> list[dict]:
    """[{job, target, needs}] for each job of ci.yml, in file order.

    Line-based on purpose (PyYAML is not guaranteed on a developer machine): a job is a 2-space key
    under the top-level `jobs:`; its target is the word after `scripts/gates.sh` in a non-comment
    line of its body. A job with no such call (e.g. `plan`) has target None.
    """
    jobs: list[dict] = []
    in_jobs = False
    cur = None
    for raw in text.splitlines():
        if re.match(r"^jobs:\s*$", raw):
            in_jobs = True
            continue
        if not in_jobs:
            continue
        if raw and not raw.startswith((" ", "#")):
            break  # another top-level key
        m = _JOB_KEY.match(raw)
        if m:
            cur = {"job": m.group(1), "target": None, "needs": []}
            jobs.append(cur)
            continue
        if cur is None or raw.lstrip().startswith("#"):
            continue
        n = re.match(r"^    needs:\s*(.*)$", raw)
        if n:
            cur["needs"] = [w for w in re.split(r"[\s,\[\]]+", n.group(1)) if w]
        g = _GATE_CALL.search(raw)
        if g and cur["target"] is None:
            cur["target"] = g.group(1)
    return jobs


def ci_gate_jobs(root: Path) -> list[dict]:
    jobs = parse_ci_jobs((root / CI_YML).read_text(encoding="utf-8"))
    return [j for j in jobs if j["target"]]


# --- affected selection: gate-diff.sh ------------------------------------------------------------

def parse_gate_diff(output: str) -> dict:
    """{targets: [...], crates: str|None, why: {target: paths}} from `gate-diff.sh --dry-run`."""
    targets: list[str] = []
    why: dict[str, str] = {}
    crates = None
    for line in output.splitlines():
        m = re.match(r"^gate-diff: ([a-z]+) <- (.*)$", line)
        if m:
            targets.append(m.group(1))
            why[m.group(1)] = m.group(2)
            continue
        c = re.match(r"^gate-diff: core crates: (nucleos-[a-z -]+?)\s*$", line)
        if c:
            crates = c.group(1)
    return {"targets": targets, "crates": crates, "why": why}


def run_text(argv, cwd, env=None, timeout=None) -> subprocess.CompletedProcess:
    return subprocess.run(argv, cwd=str(cwd), env=env, capture_output=True, text=True,
                          encoding="utf-8", errors="replace", timeout=timeout)


def head_sha(worktree: Path) -> str:
    r = run_text(["git", "rev-parse", "HEAD"], worktree)
    return r.stdout.strip()


def plan(sha: str, worktree: Path, base: str, runner=run_text) -> dict:
    env = dict(os.environ, NUCLEOS_GATE_BASE=base)
    r = runner([bash_exe(), GATE_DIFF, "--dry-run"], worktree, env)
    sel = parse_gate_diff((r.stdout or "") + "\n" + (r.stderr or ""))
    if r.returncode != 0:
        raise RuntimeError(f"gate-diff.sh failed ({r.returncode}): {(r.stderr or r.stdout)[-500:]}")
    ci = ci_gate_jobs(worktree)
    selected = [j for j in ci if j["target"] in sel["targets"]]
    # A gates.sh target ci.yml does not run is a drift worth saying aloud (see the ci.yml header).
    missing = [t for t in sel["targets"] if t not in {j["target"] for j in ci}]
    return {
        "sha": sha,
        "base": base,
        "jobs": [{"job": j["job"], "target": j["target"], "why": sel["why"].get(j["target"], "")}
                 for j in selected],
        "crates": sel["crates"],
        "targets_without_ci_job": missing,
    }


# --- flake classification: gates.sh's own functions ----------------------------------------------

def extract_functions(gates_text: str, names=FLAKE_FUNCS) -> str:
    """The bash source of the named top-level functions of gates.sh, verbatim."""
    out = []
    for name in names:
        m = re.search(r"^%s\(\) \{\n.*?^\}\n" % re.escape(name), gates_text, re.S | re.M)
        if m:
            out.append(m.group(0))
    return "\n".join(out)


def classify_flake(log_path: Path, worktree: Path, runner=run_text) -> str | None:
    """The name of the gates.sh classifier that calls this red a load flake, or None."""
    funcs = extract_functions((worktree / GATES_SH).read_text(encoding="utf-8"))
    for name in FLAKE_FUNCS:
        if f"{name}()" not in funcs:
            continue
        script = f'{funcs}\n{name} "$1"\n'
        r = runner([bash_exe(), "-c", script, "classify", str(log_path).replace("\\", "/")], worktree)
        if r.returncode == 0:
            return name
    return None


# --- running a job -------------------------------------------------------------------------------

def tail(text: str) -> str:
    lines = text.replace("\r", "").splitlines()[-TAIL_LINES:]
    s = "\n".join(lines)
    return s[-TAIL_BYTES:]


_INTEGRATION_TREE = re.compile(r"/\.nucleos(/worktrees|-trees/.*)/(postgate|integration)-")


def job_tier(worktree: Path) -> str:
    """The test tier a job run from here gets: push gates are dev gates, so `fast`, except in an
    integration checkout, where gates.sh runs `all` whatever the environment says."""
    return "all" if _INTEGRATION_TREE.search(worktree.as_posix()) else "fast"


def reusable(prev: dict, tier: str) -> bool:
    """A remembered green answers a run of `tier`. A fast green never answers a full run; a record
    without a tier predates the tiers, when every run was full."""
    return prev.get("verdict") == "pass" and prev.get("tier", "all") in ("all", tier)


def default_job_runner(target: str, worktree: Path, crates: str | None, log_path: Path) -> int:
    env = dict(os.environ, NUCLEOS_GATE_TIER="fast")
    if target == "core" and crates:
        env["NUCLEOS_GATE_CRATES"] = crates
    with open(log_path, "wb") as log:
        p = subprocess.run([bash_exe(), GATES_SH, target], cwd=str(worktree), env=env,
                           stdout=log, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL)
    return p.returncode


def run_job(job: dict, worktree: Path, crates, log_dir: Path, job_runner=default_job_runner,
            classifier=classify_flake) -> dict:
    """One job with at most one retry of a load flake. Verdict: pass | fail | not_run."""
    log_dir.mkdir(parents=True, exist_ok=True)
    started = time.time()
    attempts = []
    log_path = log_dir / f"{job['job']}.log"
    code = job_runner(job["target"], worktree, crates, log_path)
    attempts.append(code)
    flake = None
    if code not in (0, EXIT_QUEUE_TIMEOUT):
        flake = classifier(log_path, worktree)
        if flake:
            first = log_dir / f"{job['job']}.first-try.log"
            shutil.copyfile(log_path, first)
            code = job_runner(job["target"], worktree, crates, log_path)
            attempts.append(code)
    verdict = "pass" if code == 0 else ("not_run" if code == EXIT_QUEUE_TIMEOUT else "fail")
    text = log_path.read_text(encoding="utf-8", errors="replace") if log_path.exists() else ""
    return {
        "job": job["job"], "target": job["target"], "verdict": verdict, "exit": code,
        "tier": job_tier(worktree),
        "attempts": attempts, "retried_flake": flake,
        "seconds": round(time.time() - started, 1), "log": str(log_path),
        "log_tail": "" if verdict == "pass" else tail(text),
    }


# --- verdict store: <state-dir>/verdicts.json, {sha: {job: record}} ------------------------------

def store_path(state_dir: Path) -> Path:
    return state_dir / "verdicts.json"


def load_store(state_dir: Path) -> dict:
    try:
        data = json.loads(store_path(state_dir).read_text(encoding="utf-8"))
        return data if isinstance(data, dict) else {}
    except (OSError, ValueError):
        return {}


def save_store(state_dir: Path, store: dict) -> None:
    state_dir.mkdir(parents=True, exist_ok=True)
    tmp = store_path(state_dir).with_suffix(".tmp")
    tmp.write_text(json.dumps(store, indent=2, sort_keys=True), encoding="utf-8")
    os.replace(tmp, store_path(state_dir))


def event(**kw) -> None:
    print(json.dumps(kw, separators=(",", ":")), file=sys.stderr, flush=True)


def verify(sha: str, worktree: Path, state_dir: Path, base: str, force=False,
           planner=plan, runner=run_job, **runner_kw) -> dict:
    p = planner(sha, worktree, base)
    store = load_store(state_dir)
    per_sha = store.setdefault(sha, {})
    results = []
    event(event="plan", sha=sha, jobs=[j["job"] for j in p["jobs"]])
    for job in p["jobs"]:
        prev = per_sha.get(job["job"])
        if prev and reusable(prev, job_tier(worktree)) and not force:
            event(event="job", job=job["job"], verdict="pass", cached=True)
            results.append(dict(prev, cached=True))
            continue
        event(event="start", job=job["job"], target=job["target"])
        res = runner(job, worktree, p["crates"], state_dir / "logs" / sha[:12], **runner_kw)
        res["finished_at"] = int(time.time())
        res.setdefault("tier", job_tier(worktree))
        per_sha[job["job"]] = res
        save_store(state_dir, store)  # after each job: an interrupted run keeps what it learned
        event(event="job", job=job["job"], verdict=res["verdict"], seconds=res["seconds"],
              retried_flake=res["retried_flake"])
        results.append(res)
        if res["verdict"] == "fail":
            break  # the first red is the answer; later jobs would only burn the machine
    bad = next((r for r in results if r["verdict"] == "fail"), None)
    stuck = next((r for r in results if r["verdict"] == "not_run"), None)
    verdict = "red" if bad else ("not_run" if stuck else "green")
    out = {"sha": sha, "verdict": verdict, "jobs": results}
    culprit = bad or stuck
    if culprit:
        out["failing_job"] = culprit["job"]
        out["log_tail"] = culprit.get("log_tail", "")
    event(event="verdict", sha=sha, verdict=verdict, failing_job=out.get("failing_job"))
    return out


def main(argv=None) -> int:
    ap = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    sub = ap.add_subparsers(dest="cmd", required=True)
    for name in ("plan", "verify"):
        sp = sub.add_parser(name)
        sp.add_argument("--sha", required=True)
        sp.add_argument("--worktree", default=".")
        sp.add_argument("--base", default="origin/master")
        if name == "verify":
            sp.add_argument("--state-dir", required=True)
            sp.add_argument("--force", action="store_true", help="re-run jobs already green for this sha")
    a = ap.parse_args(argv)
    wt = Path(a.worktree).resolve()
    try:
        head = head_sha(wt)
        if head and not (head.startswith(a.sha) or a.sha.startswith(head)):
            raise RuntimeError(f"worktree HEAD {head[:12]} is not --sha {a.sha[:12]}")
        if a.cmd == "plan":
            print(json.dumps(plan(a.sha, wt, a.base), indent=2))
            return 0
        out = verify(a.sha, wt, Path(a.state_dir), a.base, a.force)
    except Exception as e:  # noqa: BLE001 - the CLI's contract is JSON, whatever went wrong
        print(json.dumps({"verdict": "error", "error": str(e)}))
        return 2
    print(json.dumps(out, indent=2))
    return {"green": 0, "red": 1, "not_run": EXIT_QUEUE_TIMEOUT}[out["verdict"]]


if __name__ == "__main__":
    sys.exit(main())
