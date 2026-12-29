/** What is running right now: the one list that feeds both the lights and the times. */
import type { RingLink, RingNode, RingSpan, RingSpanKind } from "../types";
import { isPostgate, runPlace, runSince, unitKey, type BranchRef, type Linkage } from "./linkage";
import type { RawState } from "./raw";
import { plainPath, ts } from "./time";

export interface Running {
  nodes: RingNode[];
  links: RingLink[];
  spans: RingSpan[];
}

/**
 * Lights and spans of the running checks and agents. `nodeIds` maps `"tree\nbranch"` to the id of
 * a drawn branch. Only what is known to be on master lights the core; other work outside every tree
 * ("Other", "Agent") keeps its span but gets no node.
 */
export function running(raw: RawState, link: Linkage, nodeIds: Map<string, string>, now: number): Running {
  const out: Running = { nodes: [], links: [], spans: [] };
  const add = (id: string, ref: BranchRef | null, k: RingSpanKind, part: string | null, since: number | null, where: string) => {
    const [tid, n] = ref ?? [null, null];
    const on = (tid && n && nodeIds.get(`${tid}\n${n}`)) || (tid ? `t:${tid}` : "p");
    const place = !tid ? "p" : n === null || n === "root" ? tid : `${tid}/${n}`;
    out.spans.push({ place, k, g: part ?? "", a: since, where });
    if (!tid && where !== "Master") return;
    const verb = k === "test" ? "Testing" : "Checking";
    const name = k === "agent" ? "Agent run" : tid ? `${verb} ${part ?? ""}`.trim() : `${where}: ${verb.toLowerCase()}`;
    out.nodes.push({ id, kind: "check", on, name, part, last: now });
    out.links.push({ a: on, b: id, kind: "check" });
  };

  for (const u of raw.queue) {
    if (u.status !== "running") continue;
    const ref = unitKey(u, link);
    const master = !ref && isPostgate(u);
    // An unlinked check is unknown until its worktree is confirmed to be no tree's.
    if (!ref && !master && raw.outside && !raw.outside.has(plainPath(u.worktree))) continue;
    add(`c:${u.unit}`, ref, u.kind === "test" ? "test" : "check", u.group ?? null, ts(u.started_at), ref ? "" : master ? "Master" : "Other");
  }
  for (const r of raw.runs) {
    if (r.status !== "running") continue;
    const ref = runPlace(r, link, now);
    if (ref === "unknown") continue;
    const inside = ref === "loose" ? null : ref;
    add(`r:${r.id}`, inside, "agent", null, runSince(r), inside ? "" : "Agent");
  }
  out.spans.sort((a, b) => (a.a || now) - (b.a || now));
  return out;
}
