// What is running, counted; units are never added together.
import type { LivingProject, LivingRun, LivingTop, LivingTree } from "../types";
import { plural } from "./base";

export type TreeStateName = "stuck" | "working" | "testing" | "quiet";
export type WordClass = "w" | "s" | "q";
export type Word = [string, WordClass];

export interface Counts {
  agents: number;
  testing: number;
  stuck: number;
  sessions: number;
  waiting: number;
}

export const treeRuns = (t: LivingTree): LivingRun[] => t.runs.concat(...t.branches.map((b) => b.runs));

export function treeState(t: LivingTree): { agents: number; tests: number; state: TreeStateName } {
  const r = treeRuns(t);
  const agents = r.filter((x) => x.kind === "agent").length;
  const tests = r.length - agents;
  return { agents, tests, state: t.stuck ? "stuck" : agents ? "working" : tests ? "testing" : "quiet" };
}

export function countsOf(projects: readonly Pick<LivingProject, "trees">[], top: readonly LivingTop[]): Counts {
  const c: Counts = { agents: 0, testing: 0, stuck: 0, sessions: 0, waiting: 0 };
  for (const p of projects)
    for (const t of p.trees) {
      const s = treeState(t);
      c.agents += s.agents;
      if (s.state === "stuck") c.stuck++;
      else if (s.state === "testing") c.testing++;
      else if (s.state === "quiet") c.waiting++;
    }
  for (const x of top) {
    if (x.kind === "agent") c.agents++;
    if (x.kind === "session") c.sessions++;
  }
  return c;
}

export function countWords(c: Partial<Counts>, long?: boolean): Word[] {
  const out: Word[] = [];
  if (c.agents) out.push([plural(c.agents, "agent"), "w"]);
  if (c.testing) out.push([c.testing + (long ? " " + (c.testing === 1 ? "tree" : "trees") : "") + " testing", "w"]);
  if (c.stuck) out.push([c.stuck + " stuck", "s"]);
  if (c.sessions) out.push([plural(c.sessions, "session"), "q"]);
  return out;
}
