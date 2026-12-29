// The marks of a project's trees, wherever its rows stand.
import type { LivingRun, LivingTree } from "../types";
import type { Point } from "./base";
import { treeRuns } from "./counts";
import type { Active, Mark, Marks } from "./marks";

export const RANK: Record<string, number> = { stuck: 0, working: 1, testing: 2, quiet: 3 };

/** The "+N" mark for the trees that did not fit. */
export function foldOf(I: Active, ids: number[]) {
  const f = { agents: 0, testing: 0, stuck: 0, waiting: 0, working: 0 };
  const key = { stuck: "stuck", testing: "testing", quiet: "waiting", working: "working" } as const;
  for (const j of ids) {
    f.agents += I.ts[j].agents;
    f[key[I.ts[j].state as keyof typeof key]]++;
  }
  return {
    id: "f:" + I.p.key,
    level: "tree" as const,
    kind: "fold",
    parent: "p:" + I.p.key,
    pk: I.p.key,
    name: "+" + ids.length,
    state: f.stuck ? "stuck" : f.agents || f.testing ? "working" : "quiet",
    folded: f,
    agentIds: ([] as string[]).concat(...ids.map((j) => treeRuns(I.p.trees[j]).filter((r) => r.kind === "agent").map((r) => r.id))),
    count: ids.length,
  };
}

export function treeMark(I: Active, i: number, extra: Partial<Mark>): Omit<Mark, "x" | "y"> {
  const t = I.p.trees[i];
  const st = I.ts[i];
  return {
    id: "t:" + t.id, level: "tree", kind: "tree", parent: I.pm.id, pk: I.p.key, tid: t.id, name: t.name, state: st.state,
    text: t.text, since: t.since, agents: st.agents, tests: st.tests, done: t.done, ...extra,
  };
}

export function leaf(out: Marks, I: Active, t: LivingTree, r: LivingRun, parent: Mark, x: number, y: number) {
  const path: Point[] = [[parent.x, parent.y], [x, y]];
  return out.at(
    { id: "l:" + r.id, level: "leaf", kind: r.kind, parent: parent.id, pk: I.p.key, tid: t.id, name: r.name, hint: r.hint, state: "working", since: r.since, path },
    [x, y],
  );
}
