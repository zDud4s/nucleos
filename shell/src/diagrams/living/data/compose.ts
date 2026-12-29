/** The living picture out of the ring's picture, the runs, the projects and the live fleet. Pure. */
import type { FleetNode } from "../../../fleet/types";
import type { RingNode, RingSpanKind, RingTree } from "../../ring/types";
import type { LivingBranch, LivingData, LivingProject, LivingRun, LivingTop, LivingTree } from "../types";
import { history, type HistorySources } from "./history";
import { oneLine, stamp } from "./names";
import type { LivingRunRow } from "./raw";

/** The repository whose master is tested outside every tree. */
export const HOME = "nucleos";

export interface Picture extends HistorySources {
  /** Registered projects, in the daemon's order. */
  projects: string[];
  fleet: readonly FleetNode[];
}

const projectName = (key: string) => (key === HOME ? "NucleOS" : key);
const projectOfRun = (r: LivingRunRow) => (r.project_id ? String(r.project_id) : null);
const byId = (a: { id: string }, b: { id: string }) => (a.id < b.id ? -1 : a.id > b.id ? 1 : 0);

/** What is known before the trees are read: the projects and the running agents outside any tree. */
export function firstLook(rows: LivingRunRow[], projects: string[], name: (run: LivingRunRow) => string): LivingData {
  const top: LivingTop[] = rows
    .filter((r) => r.status === "running" && !r.tree_job_id)
    .map((r) => ({ id: `r:${r.id}`, kind: "agent", name: name(r), project: projectOfRun(r), since: stamp(r.created_at), subs: [] }));
  const empty = projects.map((key) => ({ key, name: projectName(key), quiet: 0, trees: [], history: { trees: [], agents: [], done: [] } }));
  return { projects: empty, top, idleSessions: 0 };
}

/** The trees with work in them, by id. A tree with a running agent is never left out. */
function liveTrees(picture: Picture, nodes: ReadonlyMap<string, RingNode>, running: LivingRunRow[]): Map<string, LivingTree> {
  const { ring, projectOf } = picture;
  type Hot = Pick<RingTree, "id" | "name" | "group" | "text" | "kids"> & { t0: number | null };
  const hot = new Map<string, Hot>(ring.metro.trees.filter((t) => t.group !== "quiet").map((t) => [t.id, t]));
  for (const r of running) {
    const tid = r.tree_job_id;
    if (!tid || hot.has(tid)) continue;
    hot.set(tid, ring.metro.trees.find((t) => t.id === tid) ?? { id: tid, name: tid, group: "working", kids: [], text: "", t0: null });
  }

  const spans = ring.agents.spans;
  const since = (place: string, kind: RingSpanKind, part: string | null | undefined) =>
    spans.find((s) => s.place === place && s.k === kind && s.g === (part ?? "") && s.a !== null && s.a > 0)?.a ?? null;
  const tests = new Map<string, RingNode[]>();
  const agentOn = new Set<string>();
  for (const n of nodes.values()) {
    if (n.kind !== "check") continue;
    if (n.id.startsWith("r:")) agentOn.add(n.on!);
    else tests.set(n.on!, [...(tests.get(n.on!) ?? []), n]);
  }
  const testRuns = (on: string, place: string): LivingRun[] =>
    (tests.get(on) ?? []).map((n) => ({
      id: n.id,
      kind: "test",
      name: n.name,
      since: since(place, n.name.startsWith("Checking") ? "check" : "test", n.part),
    }));

  const trees = new Map<string, LivingTree>();
  for (const [tid, t] of hot) {
    const project = projectOf(tid);
    if (!project) continue; // not attributed yet: never guessed
    const branches: LivingBranch[] = [];
    let done = 0;
    for (const k of t.kids) {
      const node = `b:${tid}/${k.key}`;
      const runs = testRuns(node, k.key === "root" ? tid : `${tid}/${k.key}`);
      if ((k.key === "root" || k.done) && !runs.length && !agentOn.has(node)) {
        if (k.done && k.key !== "root") done++;
        continue;
      }
      const drawn = nodes.get(node);
      branches.push({
        id: k.key,
        node,
        name: drawn?.name || k.name,
        state: k.group === "stuck" ? "stuck" : "quiet",
        text: drawn?.text || k.text || "",
        since: k.live || null,
        runs,
      });
    }
    const drawn = nodes.get(`t:${tid}`);
    trees.set(tid, {
      id: tid,
      project,
      name: drawn?.name || t.name,
      stuck: t.group === "stuck",
      text: drawn?.text || t.text || "",
      since: t.t0,
      branches,
      runs: testRuns(`t:${tid}`, tid),
      done,
    });
  }
  return trees;
}

/** Interactive sessions at the top of the fleet with their busy subagents; idle ones are counted. */
function sessions(fleet: readonly FleetNode[], known: ReadonlySet<string>): { top: LivingTop[]; idle: number } {
  const nodes = [...fleet].sort(byId);
  const top: LivingTop[] = [];
  let idle = 0;
  for (const n of nodes) {
    if (n.run_id != null || n.depth !== 0) continue;
    const subs = nodes
      .filter((c) => c.root_id === n.id && c.id !== n.id && c.state === "busy")
      .map((c) => ({ id: c.id, name: oneLine(c.label) || c.role || "Subagent", since: stamp(c.started_at) }));
    if (n.state !== "busy" && !subs.length) {
      if (n.state === "idle") idle++;
      continue;
    }
    const project = n.project && known.has(n.project) ? n.project : null;
    top.push({ id: `s:${n.id}`, kind: "session", name: oneLine(n.label) || "Session", project, since: stamp(n.started_at), subs });
  }
  return { top, idle };
}

/** Checks of the merged result and of worktrees no tree owns. */
function loose(picture: Picture): LivingTop[] {
  return picture.ring.agents.spans
    .filter((s) => s.where === "Master" || s.where === "Other")
    .map((s, i) => {
      const master = s.where === "Master";
      return {
        id: `${s.where}:${s.k}:${s.g}:${i}`,
        kind: master ? "master" : "test",
        name: `${s.k === "test" ? "Testing" : "Checking"} ${master ? "master" : "an unlinked worktree"}${s.g ? ` (${s.g})` : ""}`,
        project: master ? HOME : null,
        since: s.a !== null && s.a > 0 ? s.a : null,
        subs: [],
      };
    });
}

export function compose(picture: Picture): LivingData {
  const { ring, rows, projectOf, name } = picture;
  const nodes = new Map(ring.net.nodes.map((n) => [n.id, n]));
  const running = rows.filter((r) => r.status === "running");
  const trees = liveTrees(picture, nodes, running);
  const agentOn = new Map(ring.net.nodes.filter((n) => n.kind === "check" && n.id.startsWith("r:")).map((n) => [n.id, n.on]));

  const top: LivingTop[] = [];
  for (const r of running) {
    const id = `r:${r.id}`;
    const agent = { id, kind: "agent" as const, name: name(r), hint: oneLine(r.prompt_excerpt, 160), since: stamp(r.created_at) };
    const tree = r.tree_job_id ? trees.get(r.tree_job_id) : undefined;
    if (!tree) {
      top.push({ ...agent, project: projectOfRun(r), subs: [] });
      continue;
    }
    const on = agentOn.get(id);
    (tree.branches.find((b) => b.node === on)?.runs ?? tree.runs).push(agent);
  }
  const fleet = sessions(picture.fleet, new Set(picture.projects));
  top.push(...fleet.top, ...loose(picture));

  const keys = new Set(picture.projects);
  for (const t of trees.values()) keys.add(t.project);
  for (const x of top) if (x.project) keys.add(x.project);
  const projects: LivingProject[] = [...keys].map((key) => ({
    key,
    name: projectName(key),
    quiet: ring.metro.trees.filter((t) => t.group === "quiet" && !trees.has(t.id) && projectOf(t.id) === key).length,
    trees: [...trees.values()].filter((t) => t.project === key).sort((a, b) => (a.since || 0) - (b.since || 0) || byId(a, b)),
    history: history(key, picture, nodes),
  }));
  return { projects, top, idleSessions: fleet.idle };
}
