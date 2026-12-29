/** What the poller reads through, how often, and the small helpers over its answers. */
import type { RawJournalTree, RawRun, RawTree, RawUnit } from "./raw";

/** An answer and when it was read (a shared cache may hand out an older one), epoch seconds. */
export interface Read<T> {
  data: T;
  at: number;
}

export interface RingIo {
  queue(): Promise<Read<RawUnit[]>>;
  runs(): Promise<Read<{ id: number | string; status?: string; tree_job_id?: string | null }[]>>;
  /** Finished and live checks, of one worktree or the latest of all. */
  history(worktree: string | null): Promise<Read<RawUnit[]>>;
  /** `maxAge` in seconds: an answer no older than this may be reused. */
  journal(maxAge: number): Promise<Read<RawJournalTree[]>>;
  tree(id: string): Promise<Read<RawTree>>;
  run(id: string, again: boolean): Promise<Read<RawRun>>;
  specs(): Promise<Read<{ path: string; title?: string | null }[]>>;
}

export const EVERY = { queue: 2.5, runs: 5, history: 30, rotate: 4, specs: 300 };
/** How often a tree only a running agent names may answer 404 before it is left alone. */
export const GIVE_UP = 3;
export const JOURNAL_MIN = 20;
export const JOURNAL_MAX = 60;
/** Seconds between journal reads while something running cannot be placed. */
export const URGENT = 8;
export const PARALLEL = 3;
export const COMPOSE_MIN = 1.5;
/** An unchanged input is composed again only for the sentences that count time. */
export const COMPOSE_MAX = 10;

export type Task =
  | { kind: "queue" | "runs" | "journal" | "specs" }
  | { kind: "history"; worktree: string | null }
  | { kind: "tree"; id: string }
  | { kind: "run"; id: string };

export const SOURCE: Record<Task["kind"], string> = {
  queue: "checks",
  runs: "agents",
  journal: "trees",
  history: "check history",
  tree: "tree detail",
  run: "agent detail",
  specs: "specs",
};

export const keyOf = (t: Task) => `${t.kind}:${t.kind === "history" ? t.worktree : "id" in t ? t.id : ""}`;

export const hash = (s: string) => {
  let h = 0x811c9dc5;
  for (let i = 0; i < s.length; i++) h = Math.imul(h ^ s.charCodeAt(i), 0x01000193);
  return (h >>> 0).toString(16).padStart(8, "0");
};

/** The fields of a journal row whose change means the tree itself should be read again. */
export const signature = (t: RawJournalTree) =>
  JSON.stringify([t.state, t.waiting, t.branches.map((b) => [b.name, b.journal.length, b.gates.length])]);
