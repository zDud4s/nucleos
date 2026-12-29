// What the address asks for, as lines of time: only what the data holds.
import type { LivingAgent, LivingData, LivingDone, LivingRoute, RingBranch, RingTree } from "../types";
import type { Lane, Model, SegmentKind, Station } from "./metro";

export const WORK: Record<SegmentKind, string> = { B: "Agent run", T: "Test", F: "Fix", W: "Waiting" };
export const clockOf = (t: number) => new Date(t * 1000).toLocaleTimeString("en-GB", { hour: "2-digit", minute: "2-digit" });
export const dayOf = (t: number) => new Date(t * 1000).toLocaleDateString("en-GB", { weekday: "short", day: "numeric" });
export const when = (t: number, now: number) => (dayOf(t) === dayOf(now) ? clockOf(t) : dayOf(t) + " " + clockOf(t));
export const dur = (s: number) => {
  if (s < 90) return Math.max(1, Math.round(s)) + " s";
  const m = Math.round(s / 60);
  if (m < 90) return m + " min";
  return m < 2880 ? Math.floor(m / 60) + " h" + (m % 60 ? " " + (m % 60) + " min" : "") : Math.round(m / 1440) + " d";
};

/* stations of one branch */
function branchStations(k: RingBranch, now: number) {
  const out: Station[] = [];
  const gates = (k.gates || []).map((g) => ({ t: g[0], red: g[1] === "red", used: false }));
  const running = k.group === "working" && !!k.live;
  if (k.t0 != null) out.push({ t: k.t0, kind: "Started" });
  for (const [a, b, type] of k.segs || []) {
    if (type === "W") continue;
    const open = running && b >= now - 150;
    const s: Station = { t: a, kind: WORK[type as SegmentKind], dur: (open ? now : b) - a, running: open };
    if (type === "T") {
      const g = gates.find((x) => !x.used && x.t >= a && x.t <= b + 300);
      if (g) {
        g.used = true;
        s.result = g.red ? "Failed" : "Passed";
        s.red = g.red;
      }
    }
    out.push(s);
  }
  const bad = k.bad;
  for (const g of gates) if (!g.used) out.push({ t: g.t, kind: g.red ? "Failed" : "Passed", red: g.red });
  for (const s of out) if (s.red && k.group === "stuck" && bad && s.t >= bad[0] - 1 && s.t <= bad[1] + 300) s.orange = true;
  if (k.done && k.t1 != null) out.push({ t: k.t1, kind: /^Dropped/.test(k.text || "") ? "Dropped" : "Merged" });
  return out.sort((a, b) => a.t - b.t);
}

export const lastOf = (l: Lane) => Math.max(l.t0 ?? 0, ...l.periods.map((p) => p[1]), ...l.stations.map((s) => s.t));

function branchLane(tid: string, k: RingBranch, now: number, partial?: boolean): Lane {
  const done = !!k.done;
  return {
    partial, key: "b:" + tid + "/" + k.key, kid: k.key, name: k.name, t0: k.t0, done, running: k.group === "working" && !!k.live, stuck: k.group === "stuck",
    periods: (k.segs || []).map((s) => [s[0], s[1], s[2] as SegmentKind]), bad: k.group === "stuck" ? k.bad : null, stations: branchStations(k, now), state: k.text || "",
    t1: done ? (k.t1 ?? now) : now, merged: done && !/^Dropped/.test(k.text || ""), parent: k.parent && k.parent !== "root" ? "b:" + tid + "/" + k.parent : null,
  };
}

function treeLane(t: RingTree, now: number): Lane {
  const stations: Station[] = t.t0 != null ? [{ t: t.t0, kind: "Started" }] : [];
  for (const k of t.kids) {
    if (k.done && k.key !== "root" && k.t1 != null) stations.push({ t: k.t1, kind: /^Dropped/.test(k.text || "") ? "Dropped" : "Merged", what: k.name });
    for (const g of k.gates || [])
      stations.push({
        t: g[0], kind: g[1] === "red" ? "Failed" : "Passed", red: g[1] === "red", what: k.name,
        orange: g[1] === "red" && k.group === "stuck" && !!k.bad && g[0] >= k.bad[0] - 1 && g[0] <= k.bad[1] + 300,
      });
  }
  return {
    partial: t.partial, key: "t:" + t.id, tid: t.id, name: t.name, t0: t.t0, t1: now, running: t.group === "working", stuck: t.group === "stuck", state: t.text || "",
    periods: (t.segs || []).map((s) => [s[0], s[1], s[2] as SegmentKind]), bad: t.group === "stuck" ? t.bad : null, stations: stations.sort((a, b) => a.t - b.t),
  };
}

function agentLane(a: LivingAgent, now: number): Lane {
  const running = a.until == null;
  const t1 = running ? now : a.until!;
  const stations: Station[] = [{ t: a.since!, kind: "Agent run", dur: t1 - a.since!, running }];
  if (!running) stations.push({ t: a.until!, kind: "Finished", result: a.status && a.status !== "completed" ? a.status[0].toUpperCase() + a.status.slice(1) : "" });
  return {
    key: "x:" + a.id, agent: true, name: a.name, t0: a.since!, t1, running, done: !running, merged: !running, periods: [[a.since!, t1, "B"]], stations,
    state: running ? "Agent running" : "Agent · " + dur(t1 - a.since!), hint: a.hint ?? undefined,
  };
}

/* finished tree: its life and the merges the journal holds, nothing invented */
function doneLane(d: LivingDone): Lane {
  const stations: Station[] = [{ t: d.since!, kind: "Started" }];
  for (const b of d.branches || []) for (const at of b.at || []) stations.push({ t: at, kind: "Merged", what: b.name });
  if (!stations.some((s) => s.kind === "Merged" && s.t >= d.until! - 1)) stations.push({ t: d.until!, kind: d.merged ? "Merged" : "Ended" });
  return {
    key: "d:" + d.id, ended: true, name: d.name, t0: d.since!, t1: d.until!, done: true, merged: !!d.merged, running: false, stuck: false, periods: [],
    stations: stations.sort((a, b) => a.t - b.t), state: d.merged ? "Merged " : "Ended ",
  };
}

export const testingNow = (l: Lane, now: number) => !!l.running && l.periods.some((p) => p[2] === "T" && p[1] >= now - 150);
export const rankLane = (l: Lane, now: number) => (l.stuck ? 0 : l.running && !testingNow(l, now) ? 1 : l.running ? 2 : !l.done ? 3 : 4);
export const RANGES: Record<string, number> = { "24h": 86400, "3d": 259200, all: 0 };

/** One window of time over a line: what is older is only remembered as "it began before". */
export function clip(l: Lane, ws: number | null): Lane {
  const last = lastOf(l);
  if (!ws || l.t0 == null) return { ...l, last, from: l.t0, pre: false };
  return {
    ...l, last: Math.max(last, ws), from: l.t0, pre: l.t0 < ws, t0: Math.max(l.t0, ws), t1: Math.max(l.t1 ?? ws, ws),
    periods: l.periods.filter((p) => p[1] > ws).map((p) => [Math.max(p[0], ws), p[1], p[2]]),
    stations: l.stations.filter((s) => s.t >= ws), earlier: l.stations.filter((s) => s.t < ws).length,
  };
}

/** What the address asks for, as lines; null while there is nothing to draw. */
export function metroModel(data: LivingData | null, view: LivingRoute, now: number, partial: boolean): Model | null {
  const p = data?.projects.find((x) => x.key === view.project);
  if (!p) return data && !partial ? { level: "none", now } : null;
  const h = p.history;
  if (!view.tree) {
    const lanes = h.trees.map((t) => treeLane(t, now)).concat(h.agents.filter((a) => a.since).map((a) => agentLane(a, now)), h.done.map(doneLane));
    const t0 = Math.min(now, ...lanes.map((l) => l.t0 ?? now));
    const trunk: Lane = { key: "p:" + p.key, name: p.name, t0, t1: now, periods: [], stations: [], trunk: true, running: lanes.some((l) => l.running), state: "" };
    return { level: "project", now, trunk, lanes };
  }
  const tree = h.trees.find((t) => t.id === view.tree);
  if (!tree) return { level: "none", now };
  const kids = tree.kids.map((k) => branchLane(tree.id, k, now, tree.partial));
  const root = kids.find((l) => l.kid === "root");
  const trunk: Lane = {
    key: "t:" + tree.id, name: "Main line", t0: Math.min(tree.t0 ?? now, ...kids.map((k) => k.t0 ?? now)), t1: now, trunk: true,
    partial: tree.partial, periods: root ? root.periods : [], bad: root && root.bad, stations: root ? root.stations.filter((s) => s.kind !== "Started") : [],
    running: !!(root && root.running), stuck: !!(root && root.stuck), state: root && root.running ? root.state : "",
  };
  trunk.stations.unshift({ t: trunk.t0!, kind: "Started" });
  if (!view.branch) return { level: "tree", now, trunk, lanes: kids.filter((l) => l.kid !== "root") };
  const one = view.branch === "root" ? root : kids.find((l) => l.kid === view.branch);
  if (!one) return { level: "none", now };
  if (view.branch === "root") return { level: "branch", now, trunk: { ...trunk, stations: one.stations }, lanes: [] };
  const base = kids.find((l) => l.key === one.parent) || trunk;
  return {
    level: "branch", now,
    trunk: { ...base, trunk: true, stations: [], periods: base.periods, t0: Math.min(base.t0 ?? now, one.t0 ?? now) },
    lanes: [{ ...one, parent: null }],
  };
}
