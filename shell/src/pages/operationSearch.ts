// §spec diagramas-vivos: the operation page's layer is its address, and nothing else.
import type { LivingRoute } from "../diagrams/living/types";

/**
 * No param: the living logo, the projects around the daemon; `focus=<project>` zooms into one,
 * `ring=<tree id>` into one of its trees and `lane=<branch>` into one of that tree's branches;
 * `span=3d|all` widens the time window and `fold=<n>` turns to a later page of folded lines.
 * Every other param names the older room:
 * `layer=room`: its root, the system. `layer=trees`: the trees. `layer=agents`: every agent session. `tree=<id>`:
 * one tree's metro. `project` filters the trees (kept while one of them is open) and the sessions.
 *
 * On any layer, the node drawer is open when the address says so: `node=<fleet node id>` (for
 * example `daemon:run-12`), or `job=<job id>`, which opens the session of that job's newest live
 * run (else its newest run). `node` wins when both are given.
 */
export interface OperationSearch {
  layer?: "room" | "trees" | "agents" | "stage" | "machine";
  /** With `layer=stage`: the root circle opened (`inbox`, `gate`, `queue` or `master`; Build is `layer=trees`). */
  stage?: string;
  tree?: string;
  /** With `tree`: one branch's lane. */
  branch?: string;
  project?: string;
  node?: string;
  job?: number;
  /** The living logo's zoomed project; this and what follows only without any of the params above. */
  focus?: string;
  /** With `focus`: the zoomed tree. */
  ring?: string;
  /** With `ring`: the zoomed branch. */
  lane?: string;
  /** With `focus`: the time window; absent is the last 24 hours. */
  span?: "3d" | "all";
  /** With `focus`: page of the folded lines; absent is the first. */
  fold?: number;
}

/** Whether the address shows the living logo: it names nothing of the older room. */
export function isLiving(search: OperationSearch): boolean {
  const { layer, stage, tree, branch, project, node, job } = search;
  return [layer, stage, tree, branch, project, node, job].every((value) => value === undefined);
}

/** The `project` value that asks for the trees without one. */
export const NO_PROJECT = "no project";

// The router reads an all-digit value back as a number.
const text = (raw: unknown) => (typeof raw === "string" || typeof raw === "number" ? String(raw) : "");

/** What the drawer is open on, as the params that say it; empty when it is closed. */
export function drawerOf(search: OperationSearch): Pick<OperationSearch, "node" | "job"> {
  if (search.node !== undefined) return { node: search.node };
  return search.job !== undefined ? { job: search.job } : {};
}

export function validateOperationSearch(search: Record<string, unknown>): OperationSearch {
  const tree = text(search.tree);
  const project = text(search.project);
  const node = text(search.node);
  const job = Number(text(search.job));
  const filter = project === "" ? {} : { project };
  const drawer = node !== "" ? { node } : Number.isInteger(job) && job > 0 ? { job } : {};
  const branch = text(search.branch);
  if (tree !== "") return { tree, ...(branch === "" ? {} : { branch }), ...filter, ...drawer };
  if (search.layer === "trees" || search.layer === "agents") return { layer: search.layer, ...filter, ...drawer };
  if (search.layer === "machine") return { layer: "machine", ...drawer };
  const stage = text(search.stage);
  if (search.layer === "stage" && stage !== "") return { layer: "stage", stage, ...drawer };
  if (search.layer === "room") return { layer: "room", ...filter, ...drawer };
  // A stray `stage` or `branch` has always shown the room's root.
  if (search.layer === undefined && (stage !== "" || branch !== "")) return { layer: "room", ...filter, ...drawer };
  if (project !== "" || node !== "" || "job" in drawer) return { ...filter, ...drawer };
  const span = search.span === "3d" || search.span === "all" ? search.span : undefined;
  const fold = Number(text(search.fold));
  return livingSearch({
    project: text(search.focus),
    tree: text(search.ring),
    branch: text(search.lane),
    range: span,
    page: Number.isInteger(fold) && fold > 0 ? fold : undefined,
  });
}

/** The address of a living-logo route: nothing without a project, no branch without its tree. */
export function livingSearch({ project, tree, branch, range, page }: LivingRoute): OperationSearch {
  if (!project) return {};
  return {
    focus: project,
    ...(tree ? { ring: tree, ...(branch ? { lane: branch } : {}) } : {}),
    ...(range ? { span: range } : {}),
    ...(page ? { fold: page } : {}),
  };
}

/** The layer above; the system has none. An open drawer stays open. */
export function layerAbove(search: OperationSearch): OperationSearch | null {
  if (search.tree !== undefined && search.branch !== undefined) {
    const filter = search.project === undefined ? {} : { project: search.project };
    return { tree: search.tree, ...filter, ...drawerOf(search) };
  }
  if (search.tree !== undefined) {
    const filter = search.project === undefined ? {} : { project: search.project };
    return { layer: "trees", ...filter, ...drawerOf(search) };
  }
  return search.layer !== undefined ? drawerOf(search) : null;
}
