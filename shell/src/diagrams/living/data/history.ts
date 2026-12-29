/** What one project's lines over time are drawn from. Pure. */
import type { RawJournalTree } from "../../ring/data/raw";
import type { RingData, RingNode, RingTree } from "../../ring/types";
import type { LivingAgent, LivingDone, LivingHistory } from "../types";
import { oneLine, shortTitle, stamp } from "./names";
import type { LivingRunRow } from "./raw";

/** How long an ended agent stays on the lines, seconds. */
export const RECENT = 172800;

export interface HistorySources {
  ring: RingData;
  rows: LivingRunRow[];
  /** Every row of the journal, finished trees included. */
  journal: readonly RawJournalTree[];
  projectOf: (treeId: string) => string | null;
  name: (run: LivingRunRow) => string;
  now: number;
}

/** Trees of one project that ended inside the days the daemon still lists, with their merge times. */
function finished(project: string, { journal, projectOf }: HistorySources): LivingDone[] {
  const out: LivingDone[] = [];
  for (const t of journal) {
    if (t.state !== "finished" || projectOf(t.id) !== project) continue;
    const events: number[] = [];
    const branches = (t.branches ?? []).map((b) => {
      const at: number[] = [];
      for (const e of b.journal ?? []) {
        const when = stamp(e.at);
        if (when === null) continue;
        events.push(when);
        if (e.kind === "merge") at.push(when);
      }
      return { name: b.name === "root" ? "Main line" : String(b.name), state: b.state ?? "", at: at.sort((x, y) => x - y) };
    });
    const since = stamp(t.created_at);
    if (!events.length || since === null) continue;
    const merges = branches.flatMap((b) => b.at);
    out.push({
      id: t.id,
      name: shortTitle(t),
      since,
      until: Math.max(...(merges.length ? merges : events)),
      merged: branches.filter((b) => b.at.length).length,
      branches,
    });
  }
  return out.sort((a, b) => b.until - a.until);
}

/**
 * The open trees of one project as the ring derived them (their times keep NOW_MARK), its recent
 * agents outside any tree (only those still among the last 100 runs) and its finished trees.
 */
export function history(project: string, sources: HistorySources, nodes: ReadonlyMap<string, RingNode>): LivingHistory {
  const { ring, rows, projectOf, name, now } = sources;
  const trees: RingTree[] = [];
  for (const t of ring.metro.trees) {
    if (projectOf(t.id) !== project) continue;
    const kids = t.kids.map((k) => {
      const node = nodes.get(`b:${t.id}/${k.key}`);
      return { ...k, name: k.key === "root" ? "Main line" : node?.name || k.name, text: node?.text || k.text || "" };
    });
    const node = nodes.get(`t:${t.id}`);
    trees.push({ ...t, kids, name: node?.name || t.name, text: node?.text || t.text || "" });
  }
  const agents: LivingAgent[] = [];
  for (const r of rows) {
    if (r.tree_job_id || String(r.project_id ?? "") !== project) continue;
    const since = stamp(r.created_at);
    const until = stamp(r.completed_at);
    const status = r.status ?? "";
    if (!since || (status !== "running" && (!until || now - until > RECENT))) continue;
    agents.push({
      id: `r:${r.id}`,
      since,
      until: status === "running" ? null : until,
      status,
      name: name(r),
      hint: oneLine(r.prompt_excerpt, 160),
    });
  }
  return { trees, agents, done: finished(project, sources) };
}
