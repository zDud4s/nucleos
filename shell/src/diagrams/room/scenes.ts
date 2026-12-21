// The room's scenes from live data: root, stage and machine, with the prototype's geometry
// (`sceneRoot`, `sceneStage`, `sceneMachine` of camadas.html v18). The data is the live models'
// (`buildRoot`, `buildLanes`), not the prototype's simulated world.
import type { StateKey } from "../common/encoding";
import type { Lane, HeavyStatus, Unit } from "../capacity/model";
import { markKey, type StaleMarks, EMPTY_MARKS } from "../alarms/model";
import { formatAge, type Token } from "../journey/model";
import { foldTokens, type RootModel, type RootNode, type RootStageId } from "../root/model";
import { ageOp, rad, radSys, trunc, X, Y, type SEdge, type SHead, type SNode, type Scene, type Tone } from "./types";

const TONE_OF: Record<StateKey, Tone> = {
  running: "active",
  waiting: "pending",
  red: "danger",
  stuck: "paused",
  done: "done",
  cancelled: "off",
  shadow: "shadow",
  neutral: "off",
};

export const tokenKey = (t: Token): string => `${t.kind}:${t.id}`;

/** The path a circle leads to: `[stage]`, `["machine"]`, or `[stage, "kind:id"]` for one item. */
export type RoomPath = string[];

const verdictWord = (m: RootModel): string => (m.verdict === "red" ? "red" : m.verdict === "green" ? "green" : "unknown");

export function sceneRoot(model: RootModel): Scene {
  const nodes: SNode[] = [];
  const edges: SEdge[] = [];
  model.nodes.forEach((n, i) => {
    if (n.id === "master") {
      nodes.push({
        key: "st-master",
        x: i * X,
        y: 0,
        r: 24,
        big: true,
        hue: model.verdict === "red" ? "danger" : model.verdict === "green" ? "good" : "off",
        glyph: model.verdict === "red" ? "✕" : model.verdict === "green" ? "✓" : "",
        label: "Master",
        sub: verdictWord(model),
        go: ["master"],
        busy: n.tokens.some((t) => t.state === "running"),
        title: `Master — ${verdictWord(model)}`,
        info: [["post-merge", verdictWord(model)], ["items", n.count]],
      });
      return;
    }
    const never = !n.observed;
    nodes.push({
      key: "st-" + n.id,
      x: i * X,
      y: 0,
      r: n.count ? radSys(n.count) : 14,
      big: true,
      hue: n.count ? (n.id === "inbox" ? "off" : n.stuck && n.stuck === n.count ? "paused" : "active") : "off",
      style: never ? "never" : !n.count ? "thin" : "",
      glyph: never ? "?" : String(n.count),
      label: n.label,
      sub: n.red ? `${n.red} red` : n.stuck ? `${n.stuck} stalled` : "",
      wait: n.waiting > 0,
      go: [n.id],
      title: never
        ? `${n.label} — never observed`
        : `${n.label} — ${n.count} items · ${n.waiting} waiting on you · ${n.red} red · oldest ${n.oldestAgeS === null ? "—" : formatAge(n.oldestAgeS)}`,
      info: [["items", n.count], ["waiting on you", n.waiting], ["red", n.red], ["oldest", n.oldestAgeS === null ? "—" : formatAge(n.oldestAgeS)]],
    });
  });
  model.links.forEach((l) =>
    edges.push({ key: `e-${l.from}${l.to}`, a: "st-" + l.from, b: "st-" + l.to, thr: l.width, evk: `e-${l.from}${l.to}`, blocked: l.blocked, title: `${l.flow} moved` }),
  );
  const mc = model.machine;
  nodes.push({
    key: "st-machine",
    x: 0,
    y: 205,
    r: 24,
    big: true,
    hue: mc.stuck ? "paused" : "active",
    glyph: String(mc.count),
    label: "Machine",
    go: ["machine"],
    title: `Machine — ${mc.count} running or queued`,
    info: [["items", mc.count]],
  });
  return { nodes, edges, lvl: "system", rules: [{ x1: -70, x2: 4 * X + 70, y: 122 }] };
}

function tokenNode(t: Token, stage: RootStageId, x: number, y: number, marks: StaleMarks): SNode {
  const reason = marks.get(markKey(t.kind, t.id));
  const alarmed = reason !== undefined && t.state !== "waiting" && t.state !== "done" && t.state !== "cancelled";
  const state: StateKey = alarmed ? "stuck" : t.state;
  const hue = TONE_OF[state];
  const age = t.ageS === null ? "" : formatAge(t.ageS);
  return {
    key: "it-" + tokenKey(t),
    x,
    y,
    r: 17,
    hue,
    label: trunc(t.label, 16),
    sub: t.cause ?? age,
    wait: t.state === "waiting",
    stalled: alarmed || t.state === "stuck",
    busy: state === "running",
    op: t.ageS === null ? 1 : ageOp(t.ageS * 1000),
    go: [stage, tokenKey(t)],
    title: [t.label, t.kind, t.cause, reason, age].filter(Boolean).join(" · "),
    info: [["kind", t.kind], ["state", state], ["for", age || "—"]],
  };
}

const foldNode = (key: string, x: number, y: number, k: number): SNode => ({
  key,
  x,
  y,
  r: 8,
  hue: "done",
  style: "thin",
  glyph: "+" + k,
  unfold: true,
  title: `${k} more — click to show all`,
  info: [["more", k]],
});

/** A fold of a long list; the waiting ones stay visible first. `all` shows everything (the owner clicked "+k"). */
function fold(tokens: readonly Token[], all: boolean): { shown: Token[]; hidden: number } {
  return all ? { shown: [...tokens], hidden: 0 } : foldTokens(tokens);
}

function column(tokens: readonly Token[], stage: RootStageId, x: number, all: boolean, marks: StaleMarks): SNode[] {
  const f = fold(tokens, all);
  const n = f.shown.length + (f.hidden ? 1 : 0);
  const out = f.shown.map((t, j) => tokenNode(t, stage, x, (j - (n - 1) / 2) * Y, marks));
  if (f.hidden) out.push(foldNode("more-" + x, x, (n - 1 - (n - 1) / 2) * Y, f.hidden));
  return out;
}

export function sceneStage(node: RootNode, verdict: RootModel["verdict"], unfolded: boolean, marks: StaleMarks = EMPTY_MARKS): Scene {
  const nodes: SNode[] = [];
  const edges: SEdge[] = [];
  const heads: SHead[] = [];
  const id = node.id as RootStageId;
  const tokens = [...node.tokens].sort((a, b) => (b.ageS ?? 0) - (a.ageS ?? 0));
  if (id === "queue") {
    const park = tokens.filter((t) => t.state === "waiting");
    const runAll = tokens.filter((t) => t.state !== "waiting");
    const runK = runAll.length > 6 && !unfolded ? runAll.length - 5 : 0;
    const run = runK ? runAll.slice(0, 5) : runAll;
    const n = run.length + (runK ? 1 : 0);
    if (runK) {
      nodes.push(foldNode("more-q", 0, 0, runK));
      edges.push({ key: "q-more", a: "more-q", b: "it-" + tokenKey(run[run.length - 1]) });
    }
    run.forEach((t, i) => {
      const nd = tokenNode(t, id, (n - 1 - i) * 150, 0, marks);
      nd.sub = i === 0 ? (verdict === "red" ? "held" : "next") : "queued";
      nodes.push(nd);
      if (i > 0) edges.push({ key: "q-" + tokenKey(t), a: nd.key, b: "it-" + tokenKey(run[i - 1]) });
    });
    nodes.push({
      key: "port-master",
      x: n * 150,
      y: 0,
      r: 17,
      hue: verdict === "red" ? "danger" : verdict === "green" ? "good" : "off",
      label: "master",
      go: ["master"],
      title: `Master — ${verdict}`,
      info: [["post-merge", verdict]],
    });
    if (n) edges.push({ key: "q-head", a: "it-" + tokenKey(run[0]), b: "port-master", blocked: verdict === "red", evk: "q-head" });
    const pf = fold(park, unfolded);
    pf.shown.forEach((t, i) => nodes.push(tokenNode(t, id, i * 150, Y * 1.5, marks)));
    if (pf.hidden) nodes.push(foldNode("more-qp", pf.shown.length * 150, Y * 1.5, pf.hidden));
    if (park.length) heads.push({ x: -60, y: Y * 1.5 + 4, t: "parked", l: true });
  } else if (id === "inbox") {
    const kinds = [...new Set(tokens.map((t) => t.kind))];
    kinds.forEach((kind, r) => {
      const row = tokens.filter((t) => t.kind === kind);
      const y = (r - (kinds.length - 1) / 2) * Y;
      heads.push({ x: -70, y: y + 4, t: kind, l: true });
      const f = fold(row, unfolded);
      f.shown.forEach((t, i) => nodes.push(tokenNode(t, id, i * X, y, marks)));
      if (f.hidden) nodes.push(foldNode("more-" + kind, f.shown.length * X, y, f.hidden));
    });
  } else {
    nodes.push(...column(tokens, id, 0, unfolded, marks));
  }
  return { nodes, edges, heads, lvl: "stage" };
}

const unitNode = (u: Unit, running: boolean, x: number, y: number): SNode => ({
  key: "u-" + u.id,
  x,
  y,
  r: +rad(1, 6, 5, 16).toFixed(1),
  hue: u.state === "red" ? "danger" : u.state === "waiting" ? "pending" : running ? "active" : "off",
  busy: running,
  wait: u.state === "waiting",
  label: running ? trunc(u.label, 10) : "",
  sub: u.returned ?? "",
  op: u.ageS === null ? 1 : ageOp(u.ageS * 1000, 25e3),
  title: `${u.label} — ${running ? "running" : "queued"}${u.ageS === null ? "" : " · " + formatAge(u.ageS)}`,
  info: [["unit", u.id], ["state", u.state], ["priority", u.priority ?? "—"], ["for", u.ageS === null ? "—" : formatAge(u.ageS)]],
});

export function sceneMachine(lanes: Record<"verify" | "merge", Lane>, heavy: HeavyStatus | null): Scene {
  const nodes: SNode[] = [];
  const edges: SEdge[] = [];
  const heads: SHead[] = [];
  const QX = 0, G = 36, QMAX = 6, RX = 120, RG = 92, DX = 560, LP = 140, RMAX = 4;
  const qLeft = QX - (QMAX - 1) * G;
  heads.push({ x: (qLeft + QX) / 2, y: -LP - 70, t: "queued" }, { x: RX + RG * 1.5, y: -LP - 70, t: "running" }, { x: DX, y: -LP - 70, t: "done" });
  const heavyRunning: Unit[] = (heavy?.locks ?? [])
    .filter((l) => l.alive)
    .map((l) => ({ id: "h-" + l.hash, label: l.worktree || l.hash, state: "running" as StateKey, ageS: l.acquired === null ? null : Math.max(0, Date.now() / 1000 - l.acquired), priority: null, returned: null }));
  const rows: [string, string, Unit[], Unit[], number][] = [
    ["heavy", "heavy broker", heavyRunning, [], heavy?.queued ?? 0],
    ["verify", "verify", lanes.verify.running, lanes.verify.queued, 0],
    ["git", "git ops", lanes.merge.running, lanes.merge.queued, 0],
  ];
  rows.forEach(([lane, name, running, queued, extraQueued], r) => {
    const y = (r - 1) * LP;
    heads.push({ x: qLeft - 40, y: y + 4, t: name, l: true });
    const shown = queued.length + extraQueued > QMAX ? queued.slice(0, QMAX - 1) : queued;
    shown.forEach((u, i) => {
      const n = unitNode(u, false, QX - i * G, y);
      if (i === 0) n.sub = n.sub || "next";
      nodes.push(n);
      if (i) edges.push({ key: "mq-" + u.id, a: n.key, b: "u-" + shown[i - 1].id });
    });
    const hidden = queued.length - shown.length + extraQueued;
    if (hidden > 0) {
      const kk = "u-more-" + lane;
      nodes.push({ key: kk, x: QX - (QMAX - 1) * G, y, r: 8, hue: "done", style: "thin", glyph: "+" + hidden, title: `${hidden} more queued`, info: [["more queued", hidden]] });
      if (shown.length) edges.push({ key: "mq-more-" + lane, a: kk, b: "u-" + shown[shown.length - 1].id });
    }
    const rShown = running.slice(0, RMAX);
    rShown.forEach((u, i) => nodes.push(unitNode(u, true, RX + i * RG, y)));
    if (shown[0] && rShown.length) edges.push({ key: "mr-" + lane, a: "u-" + shown[0].id, b: "u-" + rShown[0].id });
    if (running.length > RMAX) {
      const k = running.length - RMAX;
      nodes.push({ key: "u-morerun-" + lane, x: RX + RMAX * RG - 12, y, r: 8, hue: "done", style: "thin", glyph: "+" + k, title: `${k} more running`, info: [["more running", k]] });
    }
  });
  if (heavy !== null) {
    const free = Math.min(12, Math.max(0, heavy.total - heavy.occupied));
    if (free) heads.push({ x: qLeft - 40, y: -LP * 0.5 + 4, t: "free", l: true });
    for (let i = 0; i < free; i++) {
      nodes.push({ key: "u-free-" + i, x: RX + i * 26, y: -LP * 0.5, r: +(rad(1, 6, 5, 16) * 0.6).toFixed(1), hue: "off", style: "free", title: `free slot ${i + 1} of ${free}`, info: [["free slots", `${free} of ${heavy.total}`]] });
    }
  }
  return { nodes, edges, heads, lvl: "machine" };
}
