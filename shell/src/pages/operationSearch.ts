// §spec diagramas-vivos: the operation page's layer is its address, and nothing else.

/**
 * No param: the system. `layer=trees`: the trees. `layer=agents`: every agent session. `tree=<id>`:
 * one tree's metro. `project` filters the trees (kept while one of them is open) and the sessions.
 *
 * On any layer, the node drawer is open when the address says so: `node=<fleet node id>` (for
 * example `daemon:run-12`), or `job=<job id>`, which opens the session of that job's newest live
 * run (else its newest run). `node` wins when both are given.
 */
export interface OperationSearch {
  layer?: "trees" | "agents" | "stage" | "machine";
  /** With `layer=stage`: the root circle opened (`inbox`, `gate`, `queue` or `master`; Build is `layer=trees`). */
  stage?: string;
  tree?: string;
  /** With `tree`: one branch's lane. */
  branch?: string;
  project?: string;
  node?: string;
  job?: number;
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
  return drawer;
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
