// The metro map (tree item view) and the one-lane view, ported 1:1 from `camadas.html` v18 (`metro` IIFE, `collapseHist`, `rpath`).
// Pure: the prototype's globals (now(), trees, items, units, pg) are explicit arguments here; no DOM access.
import {
  ageOp,
  age,
  ageS,
  esc,
  FIX_CAP,
  M,
  TONECOL,
  trunc,
  type Prog,
  type Scene,
  type SEdge,
  type SNode,
  type SPath,
  type Tone,
} from "./types";

/* ---------- data in ---------- */

/** One history entry: `[state, time, note?]`. */
export type MetroHist = [state: string, t: number, note?: string];

export interface MetroNode {
  id: string;
  name: string;
  parent: string | null;
  state: string;
  /** "root" | "orch" | "leaf" */
  kind: string;
  hist: MetroHist[];
}

export interface MetroTree {
  /** Index 0 = the root, like the prototype's `trees[it.id]`. */
  nodes: MetroNode[];
  planned: { id: string; name: string; parent?: string }[];
}

/** A wait / question object (prototype `it.wait` / a parked branch's `n.q`). */
export interface LaneWait {
  fam: string;
  title: string;
  since: number;
  acts: [string, string][];
}

/** A Machine-layer job linked to the lane's scope (prototype `jobsFor`). */
export interface LaneJob {
  id: string;
  lane: string;
  label: string;
  t0: number;
  t1: number | null;
  state: string;
  min: number;
  prog: Prog | null;
}

/** An item referenced by the lane's context (the item itself, what it waits on, its dependents). */
export interface LaneItem {
  id: string;
  name: string;
  stage: string;
  after?: string;
}

/** A branch of a context item, as the lane's left chain reads it. */
export interface LaneBranch {
  id: string;
  name: string;
  kind: string;
  state: string;
  hist: MetroHist[];
  fix?: number;
  rescued?: boolean;
  used?: string[];
  q?: LaneWait | null;
}

export interface LaneOpts {
  it: LaneItem;
  pre: string;
  hist: MetroHist[];
  opts?: LaneWait | null;
  scope: string;
  ps: string;
  ahead?: string[];
  held?: boolean;
  stalled?: boolean;
  prog?: Prog | null;
  ctx?: boolean;
  jobs?: LaneJob[];
  /** The prototype's global `items` (context chain and dependents). */
  items?: LaneItem[];
  /** The prototype's global `trees`, by item id (context chain). */
  trees?: Record<string, LaneBranch[]>;
  /** The prototype's `itemNode(u, x, y)`, `itemSub(u)`: the item-level node builder (context chain). */
  itemNode?: (u: LaneItem, x: number, y: number) => SNode;
  itemSub?: (u: LaneItem) => string;
  /** Count of queued units for this scope (prototype `units.filter(queued)`). */
  queued?: number;
  /** The selected answer option, if any (prototype `selOpt`). */
  selOpt?: { ps: string; j: number } | null;
}

/* ---------- small prototype helpers ---------- */

export const TONE: Readonly<Record<string, Tone>> = {
  running: "active", building: "active", gating: "active", fixing: "danger", open: "active", reviewing: "active", claimed: "active", working: "active", turn: "active",
  probe: "info", bisect: "info", flake_check: "danger",
  parked: "pending", awaiting_approval: "pending", awaiting_owner: "pending", ask: "pending",
  held: "off", "waiting after": "off",
  queued: "off", new: "off", pending: "off", ready: "off", idle: "off",
  red: "danger", failed: "danger", reported: "danger",
  cancelled: "off", superseded: "off", dropped: "off",
  green: "good", merged: "done", done: "done", landed: "done", covered: "info",
};
export const toneOf = (s: string): Tone => TONE[s] || "off";

const STAGE_NAME: Readonly<Record<string, string>> = { inbox: "Inbox", build: "Build", gate: "Gate", queue: "Queue", master: "Master", machine: "Machine" };
const AUTO_MS = 120 * M; // auto_default answers a Tree decision after 2h
const deadline = (q: LaneWait | null | undefined, now: number): Prog | null =>
  q && q.fam === "Tree decision" ? { v: Math.max(0, 1 - (now - q.since) / AUTO_MS), deplete: true } : null;
const hhmmss = (t: number): string => new Date(t).toTimeString().slice(0, 8);
const ladderText = (n: LaneBranch): string => [n.fix ? "fix " + n.fix + "/" + FIX_CAP : "", n.rescued ? "rescue" : "", (n.used || []).join(", ")].filter(Boolean).join(" · ");

/** A collapsed history step. */
export interface ColHist {
  ri: number;
  st: string;
  t: number;
  label: string;
  note: string;
}

// Collapse raw history into readable steps: gating+red -> "gate ✕ N tests", fixing -> "fix k/4" / "rescue", gating that went on -> "gate ✓".
export function collapseHist(hist: MetroHist[]): ColHist[] {
  const out: ColHist[] = [];
  let fx = 0;
  for (let i = 0; i < hist.length; i++) {
    const h = hist[i], nx = hist[i + 1], st = h[0];
    if (st === "gating" && nx && nx[0] === "red") {
      const m = String(nx[2] || "").match(/(\d+) tests?/), nf = m ? +m[1] : 1 + Math.floor(nx[1] / 1000) % 5;
      out.push({ ri: i, st: "red", t: nx[1], label: "gate ✕ " + nf + " test" + (nf > 1 ? "s" : ""), note: nx[2] || "" });
      i++;
    } else if (st === "red") out.push({ ri: i, st, t: h[1], label: "gate ✕", note: h[2] || "" });
    else if (st === "fixing") { fx++; out.push({ ri: i, st, t: h[1], label: fx > FIX_CAP ? "rescue" : "fix " + fx + "/" + FIX_CAP, note: "" }); }
    else if (st === "gating" && nx) out.push({ ri: i, st: "green", t: h[1], label: "gate ✓", note: h[2] || "" });
    else out.push({ ri: i, st, t: h[1], label: st.replace(/_/g, " "), note: h[2] || "" });
  }
  return out;
}

export const BEND = 8; // ONE corner radius for every bend of a metro link (fork leave/arrive, merge leave/arrive)
export function rpath(p: [number, number][], r: number): string {
  const f = (n: number) => Math.round(n * 10) / 10;
  let d = "M" + f(p[0][0]) + " " + f(p[0][1]);
  for (let i = 1; i < p.length - 1; i++) {
    const a = p[i - 1], b = p[i], c = p[i + 1], l1 = Math.hypot(b[0] - a[0], b[1] - a[1]), l2 = Math.hypot(c[0] - b[0], c[1] - b[1]);
    if (!l1 || !l2) continue;
    const r1 = Math.min(r, l1 / 2), r2 = Math.min(r, l2 / 2);
    d += "L" + f(b[0] - (b[0] - a[0]) / l1 * r1) + " " + f(b[1] - (b[1] - a[1]) / l1 * r1) + "Q" + f(b[0]) + " " + f(b[1]) + " " + f(b[0] + (c[0] - b[0]) / l2 * r2) + " " + f(b[1] + (c[1] - b[1]) / l2 * r2);
  }
  const e = p[p.length - 1];
  return d + "L" + f(e[0]) + " " + f(e[1]);
}

/* ============================== metro map (tree item view) ============================== */
// Ported from metro.html (owner-approved rules): lanes = branches (git-graph row allocation and reuse), octilinear 0/45deg links with
// rounded corners and fade-ends, one merge node per merge on the parent lane, separate fork points, non-linear time
// x = XN - KC*ln(1+age/TAU) with a "now" hairline (nothing real right of it, planned branches dashed right of it), the join at the
// last merge, label placement (placeNames) and the layout checker. Driven by camadas' own tree data (hist, planned).

// time scale: x = XN - KC*ln(1 + ageMinutes/TAUM). TAUM is short (30 s) because the prototype's simulation moves in seconds, not in 3-minute ticks.
const KC0 = 150, TAUM = 0.5, XN0 = 1100, LH = 44, TOP = 70, MINSP = 58, ROOTX = 46;
const DBG: boolean = false; // the prototype's `?dbg` hook
// Module state, set at the start of every scene()/lane() call; XN, KC: x of the now line and px per log unit; layout() stretches both together when a crowded tree cannot fit its minimum gaps
let NOWT = 0, GS = 1, XN = XN0, KC = KC0;

const xaMin = (m: number): number => KC * Math.log(1 + Math.max(0, m) / TAUM);
const XT = (t: number): number => XN - xaMin((NOWT - t) / M);
const f = (n: number): number => Math.round(n * 10) / 10;
const NAMEW = (nm: string): number => Math.min(18, nm.length) * 6.6;
const hwOf = (n: number): number => Math.max(n, 5) * 3.15 + 3;

interface Ev {
  t: number;
  evk: string[];
  note: string;
  lab: string[];
  st: Tone;
  lad?: number;
}
interface Br {
  id: string;
  name: string;
  parent: string;
  fork: number | null;
  merged: number | null;
  dropped?: boolean;
  evs: Ev[];
  planned: boolean;
  forkEvk?: string[];
  mergeEvk?: string[] | null;
  state?: string;
  shrt?: Set<number>;
}
type Kind = "start" | "ev" | "fork" | "merge" | "join";
interface LItem {
  k: Kind;
  t: number;
  x: number;
  r: number;
  ub: number;
  gx: number;
  i?: number;
  ring?: boolean;
  rkey?: string;
  idx?: number[];
  sg?: number;
  c?: Lane;
  hw?: number;
  down?: boolean;
  lprev?: LItem;
  lb?: number;
  lp?: { up: boolean; dx: number; off: number } | null;
}
interface Lane {
  id: string;
  b: Br | null;
  pq: Lane | null;
  cy: number;
  dy: number;
  sg: number;
  items: LItem[];
  after?: Lane | null;
  fi?: LItem;
  mi?: LItem;
  sx: number;
  jx: number;
  mx: number;
  s0: number;
  nm?: { x: number; dy: number } | null;
}
interface Planned {
  b: Br;
  id: string;
  pq: Lane;
  cy: number;
  dy: number;
  sg: number;
  jx: number;
  sx: number;
  stubX: number;
}
interface Layout {
  lanes: Lane[];
  Q: Record<string, Lane>;
  planned: Planned[];
  nrows: number;
  all: boolean;
  jX: number;
  W: number;
  H: number;
  warn: string[];
  warp: (age: number) => number;
  badRings: string[];
  shr: Set<number>[];
  xn: number;
  kc: number;
}
interface Rect { x0: number; y0: number; x1: number; y1: number; o: string; lab: boolean; it?: LItem; pl?: boolean }
interface Seg { item?: LItem; n?: string; a: [number, number]; b: [number, number]; skip?: string[] }

const RANK: Record<Kind, number> = { start: 0, ev: 1, fork: 2, merge: 3, join: 4 };
const labelUp = (it: LItem): boolean => it.k === "merge" && (it.c as Lane).sg > 0;
const lastGap = (k: Kind): number => (k === "ev" || k === "merge" || k === "join" ? 26 : 16);
const ageTxt = (t: number): string => { const ms = NOWT - t; return ms < 8000 ? "now" : ms < 60000 ? Math.round(ms / 1000) + "s" : ageS(ms); }; // "now" only for what sits at the now line
const mkI = (k: Kind, t: number, extra: Partial<LItem> = {}): LItem => ({ k, t, x: 0, r: 0, ub: 0, gx: 0, ...extra });

// one-line event text: state then its real age ("now" only within seconds of the now line). "✕ 3 tests" is the full text; only when it
// does not fit beside its neighbours (layout fills b.shrt) it shortens to "✕ 3"
const evLab = (b: Br, i: number): { t: string; age: string; n: number } => {
  const e = b.evs[i], head = b.merged == null && i === b.evs.length - 1;
  const lines = !head && e.st === "pending" ? ["asked", "owner"] : e.lab;
  let t = lines.join(" ");
  if (b.shrt && b.shrt.has(i)) t = t.replace(/ (\d+) tests?$/, " $1");
  const ag = ageTxt(e.t);
  return { t, age: ag, n: t.length + 1 + ag.length };
};
const mgW = (c: Lane): number => (2 + Math.min(14, (c.b as Br).name.length) + 1 + String(ageTxt((c.b as Br).merged as number)).length) * 6.3; // full text width (mono ~6.3px/char)

function gap0(a: LItem, c: LItem): number {
  const ac = a.c as Lane;
  if (a.k === "start") return 22; // the first node sits right at the end of the fork diagonal
  if (a.k === "fork" && c.k === "fork") return ac.sg === (c.c as Lane).sg ? 44 : 16;
  if (a.k === "fork") return ac.sg < 0 ? (labelUp(c) ? 71 : 34) : (labelUp(c) ? 34 : 56);
  if (c.k === "fork") return 26;
  if (a.k === "join" || c.k === "join") return 60;
  if (a.k === "merge" && c.k === "merge") return 68;
  if (a.k === "merge" || c.k === "merge") return 64;
  return 58;
}
// two labels on the same side of the lane must not collide: widen the gap to their half widths (item.hw set by layout; side = default side)
function gap(a: LItem, c: LItem): number {
  let g = gap0(a, c);
  if (a.hw && c.hw && a.down === c.down) g = Math.max(g, a.hw + c.hw + 6); // merge labels never flip side (placeLabels only slides them), so side is reliable
  if (a.k === "merge" && c.k === "join") g = Math.max(g, (a.hw as number) + 36);
  if (a.k === "merge" && c.k === "merge") g = Math.max(g, (a.hw as number) + (c.hw as number) + 6); // a merge label may flip side while placing, so two neighbouring merges always keep their full text apart
  if (a.k === "start" && (a.sg as number) < 0 && c.hw) g = Math.max(g, c.hw - 4); // the fork diagonal of an upper lane arrives from below-left, right where the first label sits
  // a fork diagonal leaves on its own side: keep it clear of a label sitting on that side (before: label's far edge; after: label's near edge)
  if (a.k === "fork" && c.hw && c.down === ((a.c as Lane).sg > 0)) g = Math.max(g, c.hw + 40);
  if (c.k === "fork" && a.hw && a.down === ((c.c as Lane).sg > 0)) g = Math.max(g, a.hw - 6);
  return GS < 1 ? Math.max(Math.min(g, 30), g * GS) : g; // GS < 1 only when a crowded tree does not fit left of "now": tighten every gap together
}
const lgap = (a: LItem, c: LItem): number => { const g = (a.hw as number) + (c.hw as number) + 6; return GS < 1 ? Math.max(Math.min(g, 30), g * GS) : g; };

// camadas branch -> metro branch: events from the collapsed history (gate / fix ladder / owner), fork = first history entry, merge = the merged/dropped entry
function adapt(it: { id: string }, tree: MetroTree): Br[] {
  const B: Br[] = [], sc = it.id;
  tree.nodes.filter((n) => n.kind !== "root").forEach((n) => {
    const h = n.hist, end = (n.state === "merged" || n.state === "dropped") ? h[h.length - 1] : null, col = collapseHist(h), evs: Ev[] = [];
    col.forEach((e, i) => {
      const last = i === col.length - 1, ek = ["bh-e" + e.ri + "@" + sc + "/" + n.id, "bh-e" + (e.ri + 1) + "@" + sc + "/" + n.id];
      const o = { t: e.t, evk: ek, note: e.note };
      if (e.st === "red") { const m = e.label.match(/✕ (\d+ tests?)/); evs.push({ ...o, lab: m ? ["gate ✕", m[1]] : ["gate ✕"], st: "danger" }); }
      else if (e.st === "fixing") { const rs = e.label === "rescue", k = rs ? FIX_CAP + 1 : +(e.label.match(/(\d+)\//) as RegExpMatchArray)[1]; evs.push({ ...o, lab: [e.label], st: rs ? "danger" : "active", lad: k }); }
      else if (e.st === "green" && e.label === "gate ✓") evs.push({ ...o, lab: ["gate ✓"], st: "active" });
      else if (e.st === "parked") evs.push({ ...o, lab: ["needs", "owner"], st: "pending" });
      else if (last && i > 0 && !end && ["open", "building", "gating"].includes(e.st)) evs.push({ ...o, lab: [e.st], st: "active" });
    });
    B.push({ id: n.id, name: n.name, parent: n.parent as string, fork: h[0][1], merged: end ? end[1] : null, dropped: n.state === "dropped", evs, planned: false,
      forkEvk: ["be-" + n.id + "@" + sc], mergeEvk: end ? ["bh-e" + (h.length - 1) + "@" + sc + "/" + n.id] : null, state: n.state });
  });
  (tree.planned || []).forEach((q) => B.push({ id: q.id, name: q.name, parent: q.parent || "root", fork: null, merged: null, evs: [], planned: true }));
  return B;
}

// a crowded tree may not fit left of "now" at the full gap: retry with every gap scaled down together (deterministic, no pushing past now)
function layout(B: Br[]): Layout {
  let best: Layout | null = null, bw = 1e9;
  const tries: string[] = [];
  for (const [sg, s] of [[1, 1], [1.1, 1], [1.2, 1], [1.3, 1], [1.3, 0.8], [1.3, 0.6]]) {
    XN = ROOTX + (XN0 - ROOTX) * sg; KC = KC0 * sg; GS = s; // scale never past 1.3x; past that, fold rings are dropped (below) rather than the map stretched
    const nf = new Set<string>();
    let L = layout1(B, nf); // a "+n" fold ring must never sit near a diagonal: such a cluster stays unfolded (its events shown) and the layout is redone
    for (let r = 0; r < 10 && L.badRings.length; r++) { L.badRings.forEach((k) => nf.add(k)); L = layout1(B, nf); }
    L.xn = XN; L.kc = KC;
    const ws = L.warn.filter((w) => !/^DBG/.test(w)), bad = ws.filter((w) => /right of now|did not settle/.test(w)).length * 1000 + ws.length;
    tries.push(Math.round(XN) + "/" + s + ":" + ws.map((w) => w.slice(0, 90)).join(";"));
    if (bad < bw) { bw = bad; best = L; }
    if (!ws.length) break; // first scale with a clean layout, else the least bad one
  }
  const bestL = best as Layout;
  if (DBG) bestL.warn.push("DBG tries " + tries.join(" || "));
  GS = 1; XN = bestL.xn; KC = bestL.kc;
  B.forEach((b, i) => { b.shrt = bestL.shr[i]; });
  return bestL;
}

function layout1(B: Br[], noFold: Set<string>): Layout {
  const warn: string[] = [];
  const EPS = 1.5; // EPS: least x step between two distinct times anywhere in the tree (keeps the time -> x map strictly monotone)
  B.forEach((b) => { b.shrt = new Set(); });
  const kidsOf = (id: string) => B.filter((b) => b.parent === id);
  const endT = (b: Br) => (b.merged != null ? b.merged : Infinity);
  const prio = (a: Br, b: Br): number => {
    const k = kidsOf(a.id).length ? 1 : 0, l = kidsOf(b.id).length ? 1 : 0;
    if (k !== l) return k - l;
    const d = endT(b) - endT(a);
    return d ? d : ((a.fork == null ? 1e18 : a.fork) - (b.fork == null ? 1e18 : b.fork));
  };
  /* rows: reused once free; the longest-lived child gets the free row closest to its parent */
  const rowOf: Record<string, number> = { root: 0 }, occ: Record<number, [number, number][]> = {}, cnt = { up: 0, down: 0 };
  const span = (b: Br): [number, number] => (b.planned ? [NOWT + 0.5 * M, Infinity] : [b.fork as number, b.merged != null ? b.merged : Infinity]);
  const free = (r: number, s: [number, number]) => !(occ[r] || []).some((o) => o[0] <= s[1] && o[1] >= s[0]);
  const alloc = (b: Br) => {
    const pr = rowOf[b.parent], s = span(b);
    for (let d = 1; d < 40; d++) {
      let c = [pr - d, pr + d];
      if (pr !== 0) c = c.filter((r) => r !== 0 && Math.sign(r) === Math.sign(pr));
      else if (cnt.down < cnt.up) c.reverse();
      for (const r of c) if (free(r, s)) { rowOf[b.id] = r; (occ[r] = occ[r] || []).push(s); cnt[r < 0 ? "up" : "down"]++; return; }
    }
  };
  const walk = (id: string): void => { kidsOf(id).sort(prio).forEach((b) => { alloc(b); walk(b.id); }); };
  walk("root");
  const rs = [...new Set([0, ...Object.values(rowOf)])].sort((a, b) => a - b);
  const cyOf = (r: number) => TOP + rs.indexOf(r) * LH, nrows = rs.length;
  /* lanes */
  const Q: Record<string, Lane> = { root: { id: "root", b: null, pq: null, cy: cyOf(0), dy: 0, sg: 0, items: [], sx: 0, jx: 0, mx: 0, s0: 0 } };
  const lanes: Lane[] = [Q.root], planned: Planned[] = [];
  const build = (pq: Lane): void => {
    kidsOf(pq.id).sort(prio).forEach((b) => {
      const cy = cyOf(rowOf[b.id]), o = { pq, cy, dy: Math.abs(cy - pq.cy), sg: Math.sign(cy - pq.cy) };
      if (b.planned) { planned.push({ b, id: b.id, ...o, jx: 0, sx: 0, stubX: 0 }); return; }
      const q: Lane = { id: b.id, b, items: [], ...o, sx: 0, jx: 0, mx: 0, s0: 0 };
      Q[b.id] = q; lanes.push(q); build(q);
    });
  };
  build(Q.root);
  const all = B.length > 0 && B.every((b) => b.merged != null);
  // a reused row: the next occupant starts only after the previous one's merge diagonal has left
  lanes.forEach((c) => { if (!c.pq) return; c.after = lanes.filter((a) => a !== c && a.pq && a.cy === c.cy && (a.b as Br).merged != null && ((a.b as Br).merged as number) < ((c.b as Br).fork as number)).sort((x, y) => ((y.b as Br).merged as number) - ((x.b as Br).merged as number))[0] || null; });
  lanes.forEach((q) => {
    const b = q.b, it = q.items;
    it.push(mkI("start", -1e18, { sg: q.sg }));
    if (b) {
      const evs = b.evs, raw = evs.map((x) => XT(x.t)), cl: number[][] = [];
      evs.forEach((_e, i) => { const g = cl[cl.length - 1]; if (g && raw[i] - raw[g[g.length - 1]] < MINSP) g.push(i); else cl.push([i]); });
      cl.forEach((g) => {
        if (g.length >= 3) {
          const nw = g[g.length - 1], hid = g.filter((i) => i !== nw && i !== 0);
          const rkey = q.id + ":" + hid[0];
          if (hid.length >= 2 && !noFold.has(rkey)) {
            if (g.includes(0)) it.push(mkI("ev", evs[0].t, { i: 0 }));
            it.push(mkI("ev", evs[hid[hid.length - 1]].t, { ring: true, rkey, idx: hid }));
            it.push(mkI("ev", evs[nw].t, { i: nw })); return;
          }
        }
        g.forEach((i) => it.push(mkI("ev", evs[i].t, { i })));
      });
    }
    lanes.filter((c) => c.pq === q).forEach((c) => {
      const cb = c.b as Br;
      c.fi = mkI("fork", cb.fork as number, { c }); it.push(c.fi); // a fork sits at its real time through the shared map; the empty stretch to the first event is compressed by the warp, not faked
      if (cb.merged != null) { c.mi = mkI("merge", cb.merged, { c }); it.push(c.mi); }
    });
    if (!b && all) it.push(mkI("join", Math.max(...B.map((x) => x.merged as number))));
    // time order is the item order on a lane; two items of one lane never share a time (a 10 ms nudge keeps the map a function of time)
    it.sort((a, c) => a.t - c.t || RANK[a.k] - RANK[c.k]);
    for (let k = 1; k < it.length; k++) if (it[k].t <= it[k - 1].t) it[k].t = it[k - 1].t + 0.01;
    it.forEach((i) => { i.r = i.k === "start" ? -1e9 : XT(i.t); });
  });
  /* ONE time -> x map for the whole tree: every distinct time (event, fork, merge, join) is a breakpoint shared by all lanes; the solve below
     stretches an interval that needs room and the right-to-left packing compresses empty time. The axis ticks go through the same map. */
  const groups: LItem[][] = [];
  {
    const gm = new Map<string, LItem[]>();
    lanes.forEach((q) => q.items.forEach((i) => { if (i.k === "start") return; const key = i.t.toFixed(2); if (!gm.has(key)) gm.set(key, []); (gm.get(key) as LItem[]).push(i); }));
    [...gm.entries()].sort((a, c) => +a[0] - +c[0]).forEach(([, g]) => groups.push(g));
  }
  /* "✕ 3 tests" shortens to "✕ 3" only where its raw time spacing leaves no room for the full text beside the neighbours */
  lanes.forEach((q) => {
    const qb = q.b;
    if (!qb) return;
    const it = q.items;
    it.forEach((i, k) => {
      if (i.k !== "ev" || i.ring || !/ \d+ tests?$/.test(qb.evs[i.i as number].lab.join(" "))) return;
      const hwOf_ = (j: LItem) => (j.k === "ev" && !j.ring ? hwOf(evLab(qb, j.i as number).n) : j.k === "merge" ? mgW(j.c as Lane) / 2 + 4 : 0), me = hwOf_(i), p = it[k - 1], n = it[k + 1];
      if ((p && p.k !== "start" && i.r - p.r < me + hwOf_(p) + 6) || (n && n.r - i.r < me + hwOf_(n) + 6)) (qb.shrt as Set<number>).add(i.i as number);
    });
  });
  /* deterministic normalization: every real item gets an upper bound UB (never right of "now") from the backward closure of the
     minimum-gap constraints (lane chain, start offset, merge diagonal, reused-row, name widths); its wanted x (r) is clamped to it.
     A run of close events therefore packs right-to-left from "now" (compressing toward the past) and keeps time order and min gap
     with no iterative pushing; the forward solve below then never leaves the bound. */
  {
    const edges: [LItem, LItem, number][] = [], wn = (q: Lane) => (q.b ? NAMEW(q.b.name) : 0);
    lanes.forEach((q) => q.items.forEach((i) => {
      if (i.k === "ev" && !i.ring) { i.hw = hwOf(evLab(q.b as Br, i.i as number).n); i.down = true; }
      else if (i.k === "merge") { i.hw = mgW(i.c as Lane) / 2 + 4; i.down = !labelUp(i); }
    }));
    lanes.forEach((q) => { // two same-side labels never overlap, also across a fork / merge diagonal item sitting between them
      const last: Record<string, LItem> = {};
      q.items.forEach((item, i) => { if (!item.hw) return; const p = last[String(item.down)]; if (p && q.items.indexOf(p) < i - 1) item.lprev = p; last[String(item.down)] = item; });
    });
    lanes.forEach((q) => {
      q.items.forEach((item, i) => { item.ub = XN; if (i > 0) edges.push([q.items[i - 1], item, gap(q.items[i - 1], item)]); if (item.lprev) edges.push([item.lprev, item, lgap(item.lprev, item)]); });
      const s0 = q.items[0];
      if (q.pq) {
        const fi = q.fi as LItem;
        edges.push([fi, s0, q.dy]);
        if (q.mi) { const l = q.items[q.items.length - 1]; edges.push([l, q.mi, lastGap(l.k) + q.dy]); }
        const fa = (fi.c as Lane).after;
        if (fa && fa.mi) edges.push([fa.mi, fi, 24 - fa.dy - (fi.c as Lane).dy]);
      }
      q.items.forEach((item) => {
        const ic = item.c as Lane;
        if (item.k === "fork" && q.b) edges.push([s0, item, ic.sg < 0 ? wn(q) - 9 : 20]);
        if (item.k === "merge" && ic.sg < 0 && q.b) edges.push([s0, item, wn(q) + 39]);
        if (item.k === "fork" && ic.after && ic.after.mi) edges.push([ic.after.mi, item, 24 - ic.after.dy - ic.dy]);
      });
    });
    groups.forEach((g, k) => { if (k > 0) edges.push([groups[k - 1][0], g[0], EPS]); }); // distinct times keep their order across lanes
    for (let n = 0; n < 600; n++) {
      let ch = false;
      edges.forEach((e) => { const u = e[1].ub - e[2]; if (u < e[0].ub - 0.01) { e[0].ub = u; ch = true; } });
      groups.forEach((g) => { const m = Math.min(...g.map((i) => i.ub)); g.forEach((i) => { if (i.ub > m + 0.01) { i.ub = m; ch = true; } }); }); // equal times share one bound
      if (!ch) break;
    }
    lanes.forEach((q) => q.items.forEach((item) => { if (item.k !== "start" && item.r > item.ub) item.r = item.ub; }));
  }
  /* spread to a fixpoint (positions only ever move right) */
  const solve = () => {
    lanes.forEach((q) => q.items.forEach((i) => { i.gx = 0; }));
    for (let n = 0; n < 160; n++) {
      let ch = false;
      lanes.forEach((q) => {
        let prev: LItem | null = null;
        q.items.forEach((item) => {
          let x: number;
          if (item.k === "start") x = q.pq ? (q.fi as LItem).x + q.dy : ROOTX;
          else {
            const pv = prev as LItem;
            x = Math.max(item.r, pv.x + gap(pv, item), item.gx || 0);
            if (item.lprev) x = Math.max(x, item.lprev.x + lgap(item.lprev, item));
            const s0 = q.items[0].x, ic = item.c as Lane;
            if (item.k === "fork" && ic.after && ic.after.mi) x = Math.max(x, ic.after.mi.x - ic.after.dy + 24 - ic.dy);
            if (item.k === "fork") x = Math.max(x, ic.sg < 0 ? (q.b ? s0 + NAMEW(q.b.name) - 9 : 100) : (q.b ? s0 + 20 : 56));
            x = Math.max(x, item.lb || 0);
            if (item.k === "merge") {
              const c = ic, l = c.items[c.items.length - 1];
              x = Math.max(x, l.x + lastGap(l.k) + c.dy);
              if (c.sg < 0) x = Math.max(x, q.b ? s0 + NAMEW(q.b.name) + 39 : 160); else if (!q.b) x = Math.max(x, 105);
              x = Math.max(x, item.lb || 0);
            }
          }
          if (Math.abs(x - item.x) > 0.01) { ch = true; if (n === 159 && DBG) warn.push("DBG " + q.id + " " + item.k + (item.c ? ":" + item.c.id : "") + " x=" + Math.round(x) + " r=" + Math.round(item.r) + " ub=" + Math.round(item.ub)); }
          item.x = x; prev = item;
        });
      });
      { let pm = -1e9; // one x per distinct time, and later times strictly right of earlier ones, across all lanes
        groups.forEach((g) => { const m = Math.max(pm + EPS, ...g.map((i) => i.x)); g.forEach((i) => { if (i.x < m - 0.01) ch = true; i.gx = m; }); pm = m; }); }
      if (!ch) break;
      if (n === 159) warn.push("layout did not settle");
    }
    lanes.forEach((q) => { q.sx = q.items[0].x; if (q.pq) { q.jx = (q.fi as LItem).x; if (q.mi) { q.mx = q.mi.x; q.s0 = q.mx - q.dy; } } });
  };
  /* collision check: diagonals against labels and nodes */
  const nameDy = (q: Lane) => (q.b && !q.b.evs.length && q.b.merged == null ? -18 : -8);
  const nameRect = (q: Lane, m?: { x: number; dy: number } | null): [number, number, number, number] => { const x = m ? m.x : q.sx + 8, dy = m ? m.dy : nameDy(q); return [x, q.cy + dy - 9, x + NAMEW((q.b as Br).name), q.cy + dy + 1]; };
  /* event / merge label box: default side (events below, merges away from their diagonal), item.lp = {up,dx} once placeLabels moved it */
  const defUp = (it: LItem) => it.k === "merge" && labelUp(it);
  const labRect = (q: Lane, it: LItem): [number, number, number, number] => {
    const cy = q.cy, up = it.lp ? it.lp.up : defUp(it), dx = it.lp ? it.lp.dx : 0;
    if (it.k === "merge") {
      const mh = mgW(it.c as Lane) / 2;
      return up ? [it.x + dx - mh, cy - 21, it.x + dx + mh, cy - 10] : [it.x + dx - mh, cy + 10, it.x + dx + mh, cy + 21];
    }
    const qb = q.b as Br, e = qb.evs[it.i as number], hw = hwOf(evLab(qb, it.i as number).n) - 3, bs = e.lad || e.st === "active" ? 16 : 13; // events: one line, always below the node
    return [it.x + dx - hw, cy + bs, it.x + dx + hw, cy + bs + 10];
  };
  const mkRects = (): Rect[] => {
    const rects: Rect[] = [];
    const R = (x0: number, y0: number, x1: number, y1: number, o: string, lab?: number, it?: LItem) => { rects.push({ x0, y0, x1, y1, o, lab: !!lab, it }); };
    lanes.forEach((q) => {
      const cy = q.cy;
      if (q.b) { const n = nameRect(q, q.nm); R(n[0], n[1], n[2], n[3], q.id + ":name", 1); }
      else { R(18, cy - 44, 150, cy - 32, "root:name", 1); R(ROOTX - 21, cy - 21, ROOTX + 21, cy + 21, "root:node"); R(ROOTX - 34, cy + 24, ROOTX + 34, cy + 37, "root:lab", 1); }
      q.items.forEach((it) => {
        const x = it.x;
        if (it.k === "ev") {
          if (it.ring) { R(x - 8, cy - 8, x + 8, cy + 8, q.id + ":ring", 0, it); return; }
          R(x - 15, cy - 15, x + 15, cy + 15, q.id + ":ev" + it.i, 0, it);
          const lr = labRect(q, it);
          R(lr[0], lr[1], lr[2], lr[3], q.id + ":evlab" + it.i, 1, it); rects[rects.length - 1].pl = true;
        } else if (it.k === "merge") {
          const ic = it.c as Lane;
          R(x - 10, cy - 10, x + 10, cy + 10, "mg:" + ic.id);
          const lr = labRect(q, it);
          R(lr[0], lr[1], lr[2], lr[3], "mg:" + ic.id + ":lab", 1, it); rects[rects.length - 1].pl = true;
        } else if (it.k === "join") { R(x - 17, cy - 17, x + 17, cy + 17, "join"); R(x - 40, cy + 18, x + 40, cy + 31, "join:lab", 1, it); }
        else if (it.k === "start" && q.b) R(x - 5, cy - 5, x + 5, cy + 5, "st:" + q.id, 0, q.fi);
      });
    });
    return rects;
  };
  const mkSegs = (): Seg[] => {
    const segs: Seg[] = [];
    lanes.forEach((q) => {
      if (!q.pq) return;
      segs.push({ item: q.fi, n: "fork " + q.id, a: [q.jx, q.pq.cy], b: [q.sx, q.cy], skip: ["st:" + q.id] });
      if (q.mi) segs.push({ item: q.mi, n: "merge " + q.id, a: [q.s0, q.cy], b: [q.mx, q.pq.cy], skip: ["mg:" + q.id] });
    });
    return segs;
  };
  // lane names are not obstacles here: placeNames slides them clear afterwards
  const collide = () => {
    const found: { item: LItem; obs?: LItem; txt: string }[] = [], rects = mkRects().filter((r) => !/:name$/.test(r.o) || r.o === "root:name"), segs = mkSegs();
    segs.forEach((s) => {
      const len = Math.hypot(s.b[0] - s.a[0], s.b[1] - s.a[1]), seen = new Set<string>();
      for (let d = 3; d < len - 3; d += 3) {
        const x = s.a[0] + (s.b[0] - s.a[0]) * d / len, y = s.a[1] + (s.b[1] - s.a[1]) * d / len;
        rects.forEach((r) => { if ((s.skip as string[]).includes(r.o) || seen.has(r.o)) return; if (x > r.x0 && x < r.x1 && y > r.y0 && y < r.y1) { seen.add(r.o); found.push({ item: s.item as LItem, obs: r.it, txt: (s.n as string) + " crosses " + r.o }); } });
      }
    });
    return found;
  };
  const hit = (r: number[], rects: Rect[], segs: Seg[]): boolean => {
    if (rects.some((o) => r[0] < o.x1 && r[2] > o.x0 && r[1] < o.y1 && r[3] > o.y0)) return true;
    return segs.some((s) => {
      const len = Math.hypot(s.b[0] - s.a[0], s.b[1] - s.a[1]);
      for (let d = 0; d <= len; d += 3) { const x = s.a[0] + (s.b[0] - s.a[0]) * d / len, y = s.a[1] + (s.b[1] - s.a[1]) * d / len; if (x > r[0] - 2 && x < r[2] + 2 && y > r[1] - 2 && y < r[3] + 2) return true; }
      return false;
    });
  };
  /* event / merge labels: keep the default spot unless it hits a node, another label or a diagonal; then flip side / slide sideways. Nodes never move for this. */
  const placeLabels = () => {
    const todo: { q: Lane; i: LItem }[] = [];
    lanes.forEach((q) => q.items.forEach((i) => { i.lp = null; if ((i.k === "ev" && !i.ring) || i.k === "merge") todo.push({ q, i }); }));
    todo.sort((a, b) => a.i.x - b.i.x || a.q.cy - b.q.cy);
    const segs = mkSegs().concat(planned.map((p) => ({ a: [p.jx, p.pq.cy] as [number, number], b: [p.sx, p.cy] as [number, number] })));
    const rects = mkRects().filter((r) => !r.pl);
    todo.forEach(({ q, i }) => {
      const own = i.k === "merge" ? "mg:" + (i.c as Lane).id : q.id + ":ev" + i.i, d0 = defUp(i), cands: { up: boolean; dx: number; off: number }[] = [];
      for (const dx of [0, -12, 12, -24, 24, -36, 36, -48, 48, -60, 60, -72, 72, -84, 84, -96, 96]) for (const up of (i.k === "merge" ? [d0, !d0] : [d0])) cands.push({ up, dx, off: 0 }); // events: one side only (slide sideways, never flip or lift); a merge label may take the other side
      const use = rects.filter((r) => r.o !== own);
      const pk = cands.find((c) => { i.lp = c; return !hit(labRect(q, i), use, segs); });
      if (!pk) i.lp = cands[0];
      else if (pk.up === d0 && pk.dx === 0 && !pk.off) i.lp = null;
      const r = labRect(q, i);
      rects.push({ x0: r[0], y0: r[1], x1: r[2], y1: r[3], o: own + ":lab", lab: true });
    });
  };
  for (let round = 0; round < 80; round++) {
    solve(); placeLabels();
    const cols = collide();
    if (!cols.length) break;
    if (round === 79) cols.forEach((c) => warn.push(c.txt + (DBG ? " [x=" + Math.round(c.item.x) + " r=" + Math.round(c.item.r) + " lb=" + Math.round(c.item.lb || 0) + " ub=" + Math.round(c.item.ub) + (c.obs ? " obs x=" + Math.round(c.obs.x) + " ub=" + Math.round(c.obs.ub) + " lb=" + Math.round(c.obs.lb || 0) + " t=" + Math.round((NOWT - c.obs.t) / M) + "m" : "") + " ft=" + Math.round((NOWT - c.item.t) / M) + "m]" : "")));
    // bounded nudge, rightwards only and never past the item's UB; when the diagonal's own item has no room left, nudge the obstacle instead
    cols.forEach((c) => {
      const nu = (i: LItem) => { if ((i.lb || 0) - i.r < 600 && i.x + 8 <= i.ub) { i.lb = Math.max(i.lb || 0, i.x + 8); return true; } return false; };
      if (!nu(c.item) && c.obs) nu(c.obs);
    });
  }
  lanes.forEach((q) => { if (!q.b || q.b.merged == null) q.items.forEach((i) => { if (i.x > XN + 0.5) warn.push(q.id + " " + i.k + " right of now by " + Math.round(i.x - XN)); }); });
  /* the shared warp: piecewise-linear in the log coordinate u = xaMin(age) through every (age, x) breakpoint, slope -1 older than the oldest;
     the axis ticks are drawn through this same function, so a node's x always agrees with the ticks */
  const knots = [{ u: 0, x: XN }].concat(groups.slice().reverse().map((g) => ({ u: xaMin((NOWT - g[0].t) / M), x: g[0].x })));
  const warp = (ag: number): number => {
    const u = xaMin(ag);
    if (u <= knots[0].u) return knots[0].x;
    for (let k = 1; k < knots.length; k++) if (u <= knots[k].u) { const a = knots[k - 1], c = knots[k], du = c.u - a.u; return du < 1e-9 ? c.x : a.x + (c.x - a.x) * (u - a.u) / du; }
    const l = knots[knots.length - 1];
    return l.x - (u - l.u);
  };
  { /* layout checks (shown with ?dbg): every node on the map, order across lanes, side of every axis tick, nearest free row */
    const flat: { i: LItem; q: Lane }[] = [];
    lanes.forEach((q) => q.items.forEach((i) => { if (i.k !== "start") flat.push({ i, q }); }));
    flat.sort((a, c) => a.i.t - c.i.t);
    flat.forEach(({ i, q }, k) => {
      const ag = (NOWT - i.t) / M, wx = warp(ag);
      if (Math.abs(wx - i.x) > 1) warn.push("x off axis: " + q.id + " " + i.k + " at " + Math.round(i.x) + " map " + Math.round(wx));
      if (k && i.x < flat[k - 1].i.x - 0.5) warn.push("order across lanes: " + q.id + " " + i.k);
      [1, 10, 60, 1440].forEach((m) => { const tx_ = warp(m); if (Math.abs(i.x - tx_) > 0.5 && (ag < m) !== (i.x > tx_)) warn.push("x vs " + m + "m tick: " + q.id + " " + i.k); });
    });
    const ext = (q: Lane) => [q.jx, q.mi ? q.mx : Infinity], own = (q: Lane) => [q.sx, q.mi ? q.s0 : Infinity];
    lanes.forEach((q) => {
      if (!q.pq) return;
      const r = rowOf[q.id], pr = rowOf[q.pq.id === "root" ? "root" : q.pq.id], s = Math.sign(r - pr), e = ext(q);
      for (let r2 = pr + s; r2 !== r; r2 += s) {
        const busy = lanes.some((p) => p !== q && p.pq && rowOf[p.id] === r2 && ((o: number[]) => o[0] <= e[1] && o[1] >= e[0])(own(p))) || planned.some((p) => rowOf[p.id] === r2);
        if (!busy) { warn.push("nearer row free: " + q.id + " took " + r + " but " + r2 + " was free"); break; }
      }
    });
  }
  /* lane names: keep the default spot unless it overlaps another label, a node or a diagonal; then slide right / lift / sit on the line */
  const placeNames = () => {
    const segs = mkSegs().concat(planned.map((p) => ({ a: [p.jx, p.pq.cy] as [number, number], b: [p.sx, p.cy] as [number, number] })));
    const rects = mkRects().filter((r) => !/:name$/.test(r.o) || r.o === "root:name");
    lanes.forEach((q) => {
      if (!q.b) return;
      const d0 = nameDy(q), cands: { x: number; dy: number }[] = [];
      const lx = q.sx - NAMEW(q.b.name) - 6; // preferred: above the line, left of the first node (free of the fork diagonal when the lane forks upward)
      cands.push({ x: lx, dy: d0 });
      for (let sh = 0; sh <= 200; sh += 8) cands.push({ x: q.sx + 8 + sh, dy: d0 });
      for (let sh = 8; sh <= 120; sh += 8) cands.push({ x: lx - sh, dy: d0 });
      for (let sh = 208; sh <= 760; sh += 8) cands.push({ x: q.sx + 8 + sh, dy: d0 });
      cands.push({ x: lx, dy: 16 });
      for (let sh = 0; sh <= 240; sh += 8) cands.push({ x: q.sx + 8 + (nameDy(q) === -18 ? 16 : 4) + sh, dy: 3.5 });
      const pk = cands.find((c) => c.x >= 6 && !hit(nameRect(q, c), rects, segs)); // never left of the canvas edge
      if (pk && !(pk.x === q.sx + 8 && pk.dy === d0)) q.nm = pk;
      if (!pk) warn.push("label overlap: " + q.id + ":name");
      const r = nameRect(q, q.nm);
      rects.push({ x0: r[0], y0: r[1], x1: r[2], y1: r[3], o: q.id + ":name", lab: true });
    });
    const labs = rects.filter((r) => r.lab);
    labs.forEach((a, i) => labs.slice(i + 1).forEach((b) => { if (a.x0 < b.x1 && a.x1 > b.x0 && a.y0 < b.y1 && a.y1 > b.y0) warn.push("label overlap: " + a.o + " / " + b.o); }));
  };
  /* planned: fork junctions right of "now" (placed before the names so a name never sits on a planned diagonal) */
  const pc: Record<string, number> = { "-1": 0, "1": 0 };
  let maxStub = 0;
  planned.forEach((p) => { p.jx = XN + 2 * BEND + 16 * pc[String(p.sg)]++; p.sx = p.jx + p.dy; p.stubX = p.sx + 46; maxStub = Math.max(maxStub, p.stubX); });
  placeNames();
  lanes.forEach((a, i) => lanes.slice(i + 1).forEach((c) => {
    if (!a.pq || !c.pq || a.cy !== c.cy) return;
    const ea = a.s0 != null ? a.s0 + 4 : XN, ec = c.s0 != null ? c.s0 + 4 : XN;
    if (a.sx - 4 < ec && c.sx - 4 < ea) warn.push("row shared by overlapping " + a.id + " / " + c.id);
  }));
  const jX = Math.max(XN + 150, maxStub + 80), W = jX + 60, H = TOP + (nrows - 1) * LH + 120;
  const badRings: string[] = [];
  {
    const segs = mkSegs(), dseg = (px: number, py: number, s: Seg) => { const dx = s.b[0] - s.a[0], dy = s.b[1] - s.a[1], l2 = dx * dx + dy * dy || 1, t = Math.max(0, Math.min(1, ((px - s.a[0]) * dx + (py - s.a[1]) * dy) / l2)); return Math.hypot(px - s.a[0] - t * dx, py - s.a[1] - t * dy); };
    lanes.forEach((q) => q.items.forEach((i) => { if (i.k === "ev" && i.ring && segs.some((s) => dseg(i.x, q.cy, s) < 18)) badRings.push(i.rkey as string); }));
  } // footprint r 8 + margin
  return { lanes, Q, planned, nrows, all, jX, W, H, warn, warp, badRings, shr: B.map((b) => new Set(b.shrt)), xn: 0, kc: 0 };
}

/** The metro map of a tree item (prototype `metro.scene(it)`): one lane per branch on the shared warped time axis. */
export function metroScene(it: { id: string; stage: string; name?: string }, tree: MetroTree, now: number): Scene {
  NOWT = now;
  const itName = it.name ?? tree.nodes[0]?.name ?? it.id;
  const B = adapt(it, tree), L = layout(B);
  const nodes: SNode[] = [], paths: SPath[] = [], dots: string[] = [], Q = L.Q, all = L.all, ry = Q.root.cy;
  const go = (b: { id: string }): string[] => [it.stage, it.id, b.id];
  const tx = (r: number, hasArc: boolean, lines: string[], ag?: string, up?: boolean, cls?: string, extra?: string | null, dx?: number, off?: number): string => {
    const base = r + (hasArc ? 6 : 3) + (off || 0); // one line: text, then the age in a smaller faint tspan
    return `<text class="mt ${cls || ""}" x="${f(dx || 0)}" y="${f(up ? -base - 1 : base + 8)}">${esc(lines.join(" "))}${ag ? ` <tspan class="ag">${esc(ag)}</tspan>` : ""}</text>` + (extra || "");
  };
  L.lanes.forEach((q) => {
    const b = q.b, cy = q.cy, merged = !!b && b.merged != null, laneOp = merged ? Math.max(0.5, ageOp(NOWT - (b as Br).merged!)) : 1;
    const anchors = q.items.filter((i) => i.k !== "fork");
    for (let i = q.pq ? 1 : 0; i < anchors.length - 1; i++) { // a child lane's first stretch belongs to its fork link (one path, one rounded corner)
      const a = anchors[i], c = anchors[i + 1];
      const red = !!b && !merged && c.k === "ev" && !c.ring && c.i === b.evs.length - 1 && b.evs[c.i as number].st === "danger";
      paths.push({ key: "m-l-" + q.id + "-" + i, pts: [[a.x, cy], [c.x, cy]], fs: !(b && a.k === "start"), fe: true, color: red ? TONECOL.danger : undefined, op: laneOp, evk: c.k === "ev" && !c.ring ? (b as Br).evs[c.i as number].evk : undefined });
    }
    const lastA = anchors[anchors.length - 1];
    if (q.pq) {
      const bb = b as Br;
      const py = q.pq.cy, only = anchors.length === 1, fp: [number, number][] = [[q.jx - BEND, py], [q.jx, py], [q.sx, cy]]; // leaves the parent lane with the same rounded corner as every other bend
      if (!only) fp.push([anchors[1].x, cy]);
      else if (merged) fp.push([q.s0, cy], [q.mx, py]);
      paths.push({ key: "m-f-" + bb.id, pts: fp, fe: !only, op: laneOp, evk: bb.forkEvk });
      if (merged && !only) {
        const s0 = q.s0, mp: [number, number][] = lastA.x < s0 - 2 ? [[lastA.x, cy], [s0, cy], [q.mx, py]] : [[s0, cy], [q.mx, py]];
        paths.push({ key: "m-g-" + bb.id, pts: mp, fs: true, fe: true, op: laneOp, evk: bb.mergeEvk ?? undefined });
      } else if (merged) { /* drawn as part of the fork path */ } else if (XN - lastA.x > 16) paths.push({ key: "m-t-" + bb.id, pts: [[lastA.x, cy], [XN, cy]], fs: true, fe: true });
    } else if (!all) { // root lane: solid up to "now", dashed (planned) only right of it
      if (XN - lastA.x > 1) paths.push({ key: "m-j0", pts: [[lastA.x, cy], [XN, cy]], fs: true });
      paths.push({ key: "m-j", pts: [[XN, cy], [L.jX, cy]], dash: true, op: 0.6 });
    }
    q.items.forEach((item) => {
      if (item.k === "start") {
        if (!b) {
          const top = B.filter((x) => x.parent === "root"), done = top.filter((x) => x.merged != null).length;
          nodes.push({ key: "m-root", x: ROOTX, y: ry, r: 16, hue: all ? "done" : "active", prog: { v: done / top.length }, glyph: all ? "✓" : "", gs: 12,
            tx: tx(16, true, ["merged " + done + "/" + top.length]) + `<text class="mt nm" x="${18 - ROOTX}" y="-32">${esc(trunc(itName, 24))}</text>`,
            title: itName + " — " + done + " of " + top.length + " branches merged (planned included)", info: [["tree", itName], ["merged", done + " of " + top.length]] });
          return;
        }
        const empty = !b.evs.length && !merged, ndx = (q.nm ? q.nm.x : q.sx + 8) - q.sx, ndy = q.nm ? q.nm.dy : empty ? -18 : -8;
        const name = `<text class="mt nm" x="${f(ndx)}" y="${f(ndy)}"><title>${esc(b.name)}</title>${esc(trunc(b.name, 18))}</text>`;
        const info: [string, string | number][] = [["branch", b.name], ["state", b.state as string], ["forked", ageTxt(b.fork as number) + " ago"]];
        if (empty) nodes.push({ key: "m-s-" + b.id, x: q.sx, y: cy, r: 10, hue: "active", busy: true, tx: tx(10, true, ["queued"], ageTxt(b.fork as number)) + name, op: 1, go: go(b), title: b.name + " — queued", info });
        else nodes.push({ key: "m-s-" + b.id, x: q.sx, y: cy, r: 4, hue: "done", style: "ghost", tx: name, op: laneOp, go: go(b), title: b.name + " — forked " + ageTxt(b.fork as number) + " ago", info });
      } else if (item.k === "ev") {
        const bb = b as Br;
        if (item.ring) {
          const idx = item.idx as number[];
          nodes.push({ key: "m-r-" + bb.id, x: item.x, y: cy, r: 7, hue: "done", style: "thin", glyph: "+" + idx.length, gs: 7.5, op: Math.min(ageOp(NOWT - bb.evs[idx[idx.length - 1]].t), laneOp), go: go(bb),
            title: bb.name + ": " + idx.length + " earlier events", info: idx.map((i): [string, string] => [ageTxt(bb.evs[i].t), bb.evs[i].lab.join(" ")]) });
          return;
        }
        const ii = item.i as number, e = bb.evs[ii], isHead = !merged && ii === bb.evs.length - 1;
        const el = evLab(bb, ii);
        let tn: Tone = e.st;
        const lines = [el.t];
        let glyph = e.lab.join(" ").includes("✓") ? "✓" : e.lab.join(" ").includes("✕") ? "✕" : e.st === "pending" ? "?" : e.lad ? (e.lad >= 5 ? "!" : String(e.lad)) : "";
        if (!isHead && (tn === "active" || tn === "pending")) tn = "done";
        if (!isHead && e.st === "pending") glyph = "?";
        const o: SNode = { key: "m-e-" + bb.id + "-" + ii, x: item.x, y: cy, r: 10, hue: tn, glyph, gs: 10, op: isHead ? 1 : Math.min(ageOp(NOWT - e.t), laneOp), go: go(bb),
          title: bb.name + ": " + e.lab.join(" ") + " (" + ageTxt(e.t) + ")", info: [["branch", bb.name], ["step", e.lab.join(" ")], ["at", hhmmss(e.t)], ["note", e.note || "—"]] };
        if (e.lad) o.fixd = { v: Math.min(e.lad, FIX_CAP), rescue: e.lad > FIX_CAP };
        if (isHead && e.st === "active") o.busy = true;
        if (isHead && e.st === "pending") o.wait = true;
        o.tx = tx(10, !!(o.fixd || o.busy), lines, el.age, item.lp ? item.lp.up : false, "", null, item.lp ? item.lp.dx : 0, item.lp ? item.lp.off : 0);
        nodes.push(o);
      } else if (item.k === "merge") {
        const c = item.c as Lane, cb = c.b as Br;
        nodes.push({ key: "m-m-" + c.id, x: item.x, y: cy, r: 8, hue: "done", glyph: cb.dropped ? "✕" : "✓", gs: 8.5, op: Math.max(0.5, ageOp(NOWT - (cb.merged as number))), go: go(cb),
          tx: tx(8, false, [(cb.dropped ? "✕ " : "← ") + trunc(cb.name, 14)], ageTxt(cb.merged as number), item.lp ? item.lp.up : c.sg > 0, "sm", null, item.lp ? item.lp.dx : 0, item.lp ? item.lp.off : 0),
          title: cb.name + (cb.dropped ? " dropped " : " merged into ") + (b ? b.name : itName) + " " + ageTxt(cb.merged as number) + " ago", info: [["branch", cb.name], [cb.dropped ? "dropped" : "merged", ageTxt(cb.merged as number) + " ago"]] });
      } else if (item.k === "join") {
        nodes.push({ key: "m-join", x: item.x, y: cy, r: 15, hue: "active", glyph: "✓", gs: 12, tx: tx(15, false, ["ready", "for queue"]), title: "all branches merged — ready for the queue", info: [["state", "ready for queue"]] });
      }
    });
  });
  L.planned.forEach((p) => {
    const py = p.pq.cy;
    paths.push({ key: "m-pl-" + p.id, pts: [[XN, py], [p.jx, py], [p.sx, p.cy], [p.stubX, p.cy]], dash: true, op: 0.75 }); // starts at "now" so its dashes line up with the parent's
    nodes.push({ key: "m-p-" + p.id, x: p.stubX, y: p.cy, r: 7, hue: "off", style: "hollow", tx: tx(7, false, ["planned"]) + `<text class="mt nm pl" x="14" y="3"><title>${esc(p.b.name)}</title>${esc(trunc(p.b.name, 18))}</text>`,
      title: p.b.name + " — planned, not started", info: [["state", "planned"]] });
  });
  if (!all) nodes.push({ key: "m-jp", x: L.jX, y: ry, r: 15, hue: "off", style: "hollow", tx: tx(15, false, ["join"]), title: "waiting for all branches to merge", info: [["state", "waiting"]] });
  // now hairline + time axis (1m / 10m / 1h / 1d)
  const nodeY = (L.nrows - 1) * LH + TOP;
  let raw = `<line x1="${XN}" y1="${TOP - 40}" x2="${XN}" y2="${f(nodeY + 46)}" style="stroke:var(--border-strong)" stroke-width="1" stroke-dasharray="2 4"/><text class="mx" x="${XN}" y="${TOP - 44}">now</text>`;
  ([["1m", 1], ["10m", 10], ["1h", 60], ["1d", 1440]] as [string, number][]).forEach(([l, m]) => {
    const x = L.warp(m); if (x < 20) return;
    raw += `<line x1="${f(x)}" y1="${f(nodeY + 58)}" x2="${f(x)}" y2="${f(nodeY + 66)}" style="stroke:var(--border-strong)"/><text class="mx ax" x="${f(x)}" y="${f(nodeY + 78)}">${l}</text>`;
  });
  raw += `<line x1="${f(Math.max(20, L.warp(1440)))}" y1="${f(nodeY + 66)}" x2="${XN}" y2="${f(nodeY + 66)}" style="stroke:var(--border)"/>` + dots.join("");
  const edges: SEdge[] = [];
  return { nodes, edges, paths, raw, bb: [0, 0, L.W, L.H], lvl: "metro", metro: true, warpX: L.warp }; // the view fits the whole map at natural size or larger, else anchors on the right ("now" + planned, see refit)
}

/* ---------- simple item view (no branches): the same grammar as the tree map, one lane ----------
   Steps sit on the shared warped time axis (same warp / ticks / hairline as the metro map). The current step shows its real age and keeps
   its live motion. Jobs running for it (the Machine layer, units linked by u.item) fork off it as short child lanes (45 deg, rounded bend) and
   merge back when done. Context at the ends: the blocking chain at the left; only the next step (dashed), one "+k" ring and the dependents at the right. */
interface ShownJob extends LaneJob { r: number; d: number; jx: number; nx: number; mx: number; px: number; ex: number }
interface Step { h: ColHist; i: number; head: boolean; label: string; at: string; hw: number; age: number; x: number }

/** The one-lane view (prototype `metro.lane(c)`). */
export function metroLane(c: LaneOpts, now: number): Scene {
  NOWT = now; XN = XN0; KC = KC0; GS = 1;
  const it = c.it, pre = c.pre, nodes: SNode[] = [], paths: SPath[] = [], col = collapseHist(c.hist), K = 8, H = col.slice(-K), skip = col.length - H.length, li = H.length - 1, R = 10;
  const items = c.items ?? [], trees = c.trees ?? {};
  const tx = (r: number, hasArc: boolean, text: string, agT?: string | null, up?: boolean, cls?: string, off?: number): string => {
    const base = r + (hasArc ? 6 : 3) + (off || 0);
    return `<text class="mt ${cls || ""}" x="0" y="${f(up ? -base - 1 : base + 8)}">${esc(text)}${agT ? ` <tspan class="ag">${esc(agT)}</tspan>` : ""}</text>`;
  };
  const steps: Step[] = H.map((h, i) => {
    const head = i === li, label = head && c.held ? "held" : h.label, at = head ? age(NOWT - h.t) : ageTxt(h.t); // the current step shows its age, never "now"
    return { h, i, head, label, at, hw: hwOf(label.length + 1 + at.length), age: (NOWT - h.t) / M, x: 0 };
  });
  const hs = steps[li], ahead = c.ahead || [];
  // ---- jobs of this scope: oldest takes the farthest row, newest the nearest, so a newer fork never crosses an older diagonal
  const shown: ShownJob[] = (c.jobs || []).slice().sort((a, b) => b.t0 - a.t0).slice(0, 4).reverse().map((j) => ({ ...j, r: 0, d: 0, jx: 0, nx: 0, mx: 0, px: 0, ex: 0 }));
  const rows = [1, -1, 2, -2].slice(0, shown.length).sort((a, b) => Math.abs(b) - Math.abs(a) || b - a);
  shown.forEach((j, k) => { j.r = rows[k]; j.d = LH * Math.abs(j.r); });
  const need = shown.length ? hs.hw + 14 + Math.max(...shown.map((j) => (j.state === "done" ? 2 * j.d + 34 : j.d + 8))) + 8 : 14; // room between the current step and "now" for the deepest fork
  hs.x = Math.min(XN - xaMin(hs.age), XN - need);
  for (let i = li - 1; i >= 0; i--) { const s = steps[i], nx_ = steps[i + 1]; s.x = Math.min(XN - xaMin(s.age), nx_.x - Math.max(58, s.hw + nx_.hw + 8)); }
  const knots = [{ u: 0, x: XN }].concat(steps.slice().reverse().map((s) => ({ u: xaMin(s.age), x: s.x })));
  const warp = (a: number): number => {
    const u = xaMin(a);
    if (u <= knots[0].u) return knots[0].x;
    for (let k = 1; k < knots.length; k++) if (u <= knots[k].u) { const p = knots[k - 1], q = knots[k], du = q.u - p.u; return du < 1e-9 ? q.x : p.x + (q.x - p.x) * (u - p.u) / du; }
    const l = knots[knots.length - 1];
    return l.x - (u - l.u);
  };
  const xc = hs.x, outer: Record<string, ShownJob> = {};
  shown.forEach((j) => {
    const side = Math.sign(j.r), d = j.d, ended = j.state === "done";
    let jx = Math.max(warp((NOWT - j.t0) / M), side > 0 ? xc + hs.hw + 14 : xc + 22);
    if (outer[side]) jx = Math.max(jx, outer[side].jx + d + 12); // outer (older) diagonal has crossed this row by then
    jx = Math.min(jx, ended ? XN - 10 - 2 * d - 24 : XN - d - 8); j.jx = jx; j.nx = jx + d;
    if (ended) { j.mx = Math.min(XN - 10, Math.max(warp((NOWT - (j.t1 as number)) / M), jx + 2 * d + 24)); j.px = (j.nx + j.mx - d) / 2; }
    else if (j.state === "failed") j.ex = Math.min(Math.max(warp((NOWT - (j.t1 as number)) / M), j.nx + 28), XN - 10);
    outer[side] = j;
  });
  // ---- rows: above the lane only what forks up, below the rest (context children and dependents go below)
  const ctxChain = (it0: LaneItem, lv: number): number => {
    const u = it0.after ? items.find((i) => i.id === it0.after) : undefined;
    if (!u || lv > 3) return 0;
    const tr = trees[u.id] || [];
    return Math.max(Math.min(3, tr.filter((n) => n.kind !== "root" && n.state !== "merged" && n.state !== "dropped").length), ctxChain(u, lv + 1));
  };
  const deps = c.scope === it.id ? items.filter((i) => i.after === it.id).slice(0, 3) : [], kk = c.opts ? c.opts.acts.length : 0;
  const upRows = Math.max(0, ...shown.filter((j) => j.r < 0).map((j) => -j.r), kk ? Math.ceil((kk - 1) / 2) : 0);
  const dnRows = Math.max(0, ...shown.filter((j) => j.r > 0).map((j) => j.r), c.ctx !== false ? ctxChain(it, 1) : 0, deps.length && !kk ? deps.length : 0, kk ? Math.ceil((kk - 1) / 2) : 0);
  const cy = TOP + upRows * LH;
  let minX = Infinity, maxX = -Infinity;
  const put = (n: SNode, hw?: number): SNode => { nodes.push(n); minX = Math.min(minX, n.x - Math.max(n.r + 14, hw || 0)); maxX = Math.max(maxX, n.x + Math.max(n.r + 14, hw || 0)); return n; };
  // ---- steps
  const sx0 = steps[0].x;
  let firstX = sx0;
  if (skip) {
    const rx = sx0 - Math.max(50, steps[0].hw + 26); firstX = rx;
    put({ key: pre + "more", x: rx, y: cy, r: 7, hue: "done", style: "thin", glyph: "+" + skip, gs: 7.5, op: Math.min(ageOp(NOWT - col[skip - 1].t), 0.9), title: skip + " earlier steps: " + col.slice(0, skip).map((h) => h.label).join(", "), info: [["earlier steps", skip]] }, 10);
    paths.push({ key: pre + "pe-more", pts: [[rx, cy], [sx0, cy]], fs: true, fe: true, op: 0.7 });
  }
  steps.forEach((s) => {
    const h = s.h, hop = !s.head || ["merged", "dropped", "done"].includes(h.st) ? ageOp(NOWT - h.t) : 1;
    let tn: Tone = toneOf(h.st), glyph = "", fixd: { v: number; rescue: boolean } | null = null;
    if (h.st === "red") { tn = "danger"; glyph = "✕"; }
    else if (h.st === "fixing") { const rs = h.label === "rescue", k = rs ? FIX_CAP + 1 : +(h.label.match(/(\d+)\//) as RegExpMatchArray)[1]; tn = rs ? "danger" : "active"; glyph = rs ? "!" : String(k); fixd = { v: Math.min(k, FIX_CAP), rescue: rs }; }
    else if (h.st === "green") glyph = "✓";
    else if (["merged", "landed", "done"].includes(h.st)) glyph = "✓";
    if (!s.head && (tn === "active" || tn === "pending")) tn = "done";
    const o: SNode = { key: pre + (skip + s.i), x: s.x, y: cy, r: R, hue: tn, glyph, gs: 10, op: hop, fixd,
      title: s.label + " — " + (s.head ? "for " : "") + s.at + (s.head ? "" : " ago") + (h.note ? " · " + h.note : ""), info: [["step", s.label], ["at", hhmmss(h.t)], ["note", h.note || "—"]] };
    if (s.head) {
      const stl = !!c.stalled;
      if (c.held) tn = "off";
      o.hue = tn;
      o.busy = !c.held && (tn === "active" || h.st === "fixing" || stl);
      if (stl) { o.hue = "paused"; o.stalled = true; o.busy = true; }
      if (c.opts) o.wait = true;
      if (c.prog) o.prog = c.prog;
      if (c.held) o.title += " · waiting after " + ((items.find((x) => x.id === it.after) || { name: undefined }).name ?? "?");
      const njob = shown.length, qd = c.queued ?? 0;
      if (njob || qd) o.title += " · " + njob + " job" + (njob === 1 ? "" : "s") + (qd ? " · " + qd + " queued" : "");
    }
    o.tx = tx(R, !!(o.fixd || o.busy || o.prog), s.label, s.at, false, "", o.wait ? 6 : 0);
    put(o, s.hw);
  });
  // lane path: segment per step pair (comet per real event), last stretch to "now"
  steps.forEach((s, i) => { if (!i) return; const p = steps[i - 1]; paths.push({ key: pre + "pe" + (skip + i), pts: [[p.x, cy], [s.x, cy]], fs: true, fe: true, op: Math.min(ageOp(NOWT - s.h.t), ageOp(NOWT - p.h.t)), evk: pre + "e" + s.h.ri + "@" + c.scope }); });
  if (XN - xc > 16) paths.push({ key: pre + "pe-now", pts: [[xc, cy], [XN, cy]], fs: true, fe: true, color: hs.h.st === "red" ? TONECOL.danger : undefined });
  // ---- jobs
  shown.forEach((j) => {
    const ny = cy + j.r * LH, up = j.r < 0, running = j.state === "running" || j.state === "stalled", failed = j.state === "failed", done = j.state === "done";
    const sh = trunc(j.label.replace(/^(verify |fix-regate )/, ""), 12), a0 = age(NOWT - j.t0), aE = j.t1 != null ? ageTxt(j.t1) : "";
    const pts: [number, number][] = [[j.jx - BEND, cy], [j.jx, cy], [j.nx, ny]];
    let nx = j.nx;
    if (done) { pts.push([j.mx - j.d, ny], [j.mx, cy]); nx = j.px; } else if (failed) { pts.push([j.ex, ny]); nx = j.ex; } else pts.push([XN, ny]);
    const t1 = j.t1 as number;
    paths.push({ key: "jp-" + j.id, pts, fs: false, fe: !failed, op: done || failed ? Math.max(0.5, ageOp(NOWT - t1, 25e3)) : 1, color: failed ? TONECOL.danger : undefined, evk: "jp-" + j.id + "@" + c.scope });
    const stl = j.state === "stalled";
    put({ key: "jb-" + j.id, x: nx, y: ny, r: 9, hue: failed ? "danger" : stl ? "paused" : done ? "done" : "active", busy: running, stalled: stl, glyph: failed ? "✕" : done ? "✓" : "", gs: 9, prog: j.prog || null,
      op: done || failed ? Math.max(0.5, ageOp(NOWT - t1, 25e3)) : 1, go: ["machine"], tx: tx(9, running, (failed ? "✕ " : "") + sh, failed || done ? aE : a0, up),
      title: j.label + " — " + (stl ? "no CPU " + Math.floor(j.min) + " min · killed at 10" : failed ? "failed" : done ? "passed" : "running " + a0) + " · " + j.lane, info: [["job", j.id], ["lane", j.lane], ["state", stl ? "stalled" : j.state], ["started", ageTxt(j.t0) + " ago"]] }, 46);
    if (done) put({ key: "jm-" + j.id, x: j.mx, y: cy, r: 6, hue: "done", style: "thin", glyph: "✓", gs: 7.5, op: Math.max(0.5, ageOp(NOWT - t1, 25e3)), title: j.label + " passed — merged back", info: [["job", j.id]] }, 8);
  });
  // ---- right of "now": the next step (dashed), one "+k" ring for the rest, then dependents
  let fx = XN;
  if (kk) {
    const ox = XN + 110, opts = c.opts as LaneWait;
    opts.acts.forEach((a, j) => {
      const dy = (j - (kk - 1) / 2) * LH, ady = Math.abs(dy), sel = !!c.selOpt && c.selOpt.ps === c.ps && c.selOpt.j === j;
      paths.push({ key: pre + "oe" + j, pts: ady < 1 ? [[XN, cy], [ox, cy]] : [[XN, cy], [ox - ady, cy], [ox, cy + dy]], dash: true, op: 0.8 });
      put({ key: pre + "o" + j, x: ox, y: cy + dy, r: R, hue: "pending", style: "hollow", ans: [c.ps, j], sel, tx: `<text class="mt nm" x="${R + 6}" y="4">${esc(trunc(a[0], 20))}</text>`,
        title: a[0], info: [["answer", a[0]], ["then", a[1]]] }, 0);
      maxX = Math.max(maxX, ox + R + 10 + trunc(a[0], 20).length * 6.6);
    });
    fx = ox;
  } else if (ahead.length) {
    put({ key: pre + "a0", x: XN + 70, y: cy, r: R, hue: "off", style: "hollow", tx: tx(R, false, ahead[0]), title: "next: " + ahead[0], info: [["next", ahead[0]]] }, hwOf(ahead[0].length));
    fx = XN + 70;
    const rest = ahead.slice(1);
    if (rest.length === 1) { put({ key: pre + "a1", x: XN + 140, y: cy, r: R, hue: "off", style: "hollow", tx: tx(R, false, rest[0]), title: rest[0], info: [["then", rest[0]]] }, hwOf(rest[0].length)); fx = XN + 140; }
    else if (rest.length > 1) { put({ key: pre + "ak", x: XN + 138, y: cy, r: 7, hue: "off", style: "hollow", glyph: "+" + rest.length, gs: 7.5, title: "then: " + rest.join(" › "), info: [["then", rest.join(", ")]] }, 10); fx = XN + 138; }
    paths.push({ key: pre + "ae", pts: [[XN, cy], [fx, cy]], dash: true, op: 0.7 });
    deps.forEach((dp, k) => {
      const r = k + 1, ny = cy + r * LH, x0 = fx + 16, ex = x0 + LH * r + 30;
      paths.push({ key: pre + "de" + k, pts: [[fx, cy], [x0, cy], [x0 + LH * r, ny], [ex, ny]], dash: true, op: 0.7 });
      put({ key: pre + "d" + k, x: ex, y: ny, r: 8, hue: "off", style: "hollow", go: [dp.stage, dp.id], tx: tx(8, false, trunc(dp.name, 16), "waits on this"), title: dp.name + " — waits on this item", info: [["item", dp.name], ["stage", STAGE_NAME[dp.stage]]] }, 60);
    });
  }
  // ---- left: the blocking chain (what this item waits / waited on), linked into the lane start
  const ctxLeft = (it0: LaneItem, xa: number, hwa: number, lv: number): void => {
    const u = it0.after ? items.find((i) => i.id === it0.after) : undefined;
    if (!u || lv > 3 || !c.itemNode || !c.itemSub) return;
    const ux = xa - Math.max(150, hwa + 90), utr = trees[u.id] || [], pend = utr.filter((n) => n.kind !== "root" && n.state !== "merged" && n.state !== "dropped").slice(0, 3), done = utr.filter((n) => n.kind !== "root").length - utr.filter((n) => n.kind !== "root" && n.state !== "merged" && n.state !== "dropped").length;
    const un = c.itemNode(u, ux, cy);
    un.key = "up-" + u.id; un.wait = false; un.r = 12; un.title = (un.title ?? "") + (done ? " · " + done + " done hidden" : "");
    un.tx = tx(12, !!(un.prog || un.busy || un.fixd), trunc(u.name, 18), c.itemSub(u), true); un.label = ""; un.sub = ""; put(un, 66);
    paths.push({ key: "up-e-" + u.id, pts: [[ux, cy], [xa, cy]], fs: true, fe: true });
    let lx = ux;
    pend.forEach((n, j) => {
      const d = LH * (j + 1), cx = ux - d - 110, cyy = cy + d, parked = n.state === "parked", lad = ladderText(n);
      paths.push({ key: "up-be-" + u.id + "-" + n.id, pts: [[cx, cyy], [ux - d, cyy], [ux, cy]], fs: true, fe: true });
      put({ key: "up-b-" + u.id + "-" + n.id, x: cx, y: cyy, r: 9, hue: toneOf(n.state), busy: toneOf(n.state) === "active" || n.state === "fixing", wait: parked, prog: parked ? deadline(n.q, NOWT) : null, fixd: (n.fix || n.rescued) ? { v: Math.min(n.fix ?? 0, FIX_CAP), rescue: !!n.rescued } : null, go: [u.stage, u.id, n.id],
        tx: tx(9, !!(parked || toneOf(n.state) === "active" || n.fix), trunc(n.name, 14), n.state, false, "", parked ? 6 : 0),
        title: n.name + " — " + n.state + (lad ? " · " + lad : "") + " · " + age(NOWT - n.hist[n.hist.length - 1][1]), info: [["kind", n.kind], ["state", n.state], ["ladder", lad || "—"]] }, 75);
      lx = Math.min(lx, cx);
    });
    ctxLeft(u, lx, pend.length ? 60 : un.r + 50, lv + 1);
  };
  if (c.ctx !== false) ctxLeft(it, firstX, steps[0].hw, 1);
  // ---- shift everything so the leftmost label starts at 28, then draw the hairline + axis
  const dx = 28 - minX, W = maxX + dx + 40, nodeY = cy + dnRows * LH, H2 = nodeY + 120;
  nodes.forEach((n) => { n.x += dx; });
  paths.forEach((p) => p.pts.forEach((q) => { q[0] += dx; }));
  const xn = XN + dx;
  let raw = `<line x1="${xn}" y1="${TOP - 40}" x2="${xn}" y2="${f(nodeY + 46)}" style="stroke:var(--border-strong)" stroke-width="1" stroke-dasharray="2 4"/><text class="mx" x="${xn}" y="${TOP - 44}">now</text>`;
  ([["1m", 1], ["10m", 10], ["1h", 60], ["1d", 1440]] as [string, number][]).forEach(([l, m]) => {
    const x = warp(m) + dx; if (x < 20) return;
    raw += `<line x1="${f(x)}" y1="${f(nodeY + 58)}" x2="${f(x)}" y2="${f(nodeY + 66)}" style="stroke:var(--border-strong)"/><text class="mx ax" x="${f(x)}" y="${f(nodeY + 78)}">${l}</text>`;
  });
  raw += `<line x1="${f(Math.max(20, warp(1440) + dx))}" y1="${f(nodeY + 66)}" x2="${xn}" y2="${f(nodeY + 66)}" style="stroke:var(--border)"/>`;
  return { nodes, edges: [], paths, raw, bb: [0, 0, W, H2], lvl: "metro", metro: true, warpX: (m: number) => warp(m) + dx }; // a long lane anchors on the right ("now" + what follows, see refit); the past is a pan to the left
}
