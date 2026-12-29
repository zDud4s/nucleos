/**
 * The feed of the living logo: the daemon in the middle, projects on the hexagon, their work
 * outside it, and every line of work over time.
 *
 * Every time is in epoch seconds. Inside `data`, {@link NOW_MARK} means "at this moment": the
 * drawing side substitutes its own clock, so a picture that did not change stays equal.
 */
import type { RingBranch, RingSource, RingTree } from "../ring/types";

export { NOW_MARK } from "../ring/types";

/** One thing running right now, on a tree or on one of its branches. */
export interface LivingRun {
  /** `r:<run id>` for an agent; a check has its own stable id. */
  id: string;
  kind: "agent" | "test";
  name: string;
  /** Start of the prompt, one line; only in the tooltip. */
  hint?: string;
  since: number | null;
}

export interface LivingBranch {
  id: string;
  /** Id of its node, `b:<tree>/<branch>`. */
  node: string;
  name: string;
  state: "stuck" | "working" | "quiet";
  text: string;
  since: number | null;
  runs: LivingRun[];
}

export interface LivingTree {
  id: string;
  /** Project key. */
  project: string;
  name: string;
  stuck: boolean;
  text: string;
  since: number | null;
  /** The live branches; finished ones are only counted, in `done`. */
  branches: LivingBranch[];
  /** What runs on the tree itself. */
  runs: LivingRun[];
  done: number;
}

/** An agent run outside any tree. `until` is null while it runs. */
export interface LivingAgent {
  id: string;
  name: string;
  hint?: string;
  since: number;
  until: number | null;
  status: string;
}

/** A finished tree. */
export interface LivingDone {
  id: string;
  name: string;
  since: number;
  until: number;
  /** How many branches merged. */
  merged: number;
  /** `at`: the merge times. */
  branches: { name: string; state: string; at: number[] }[];
}

export interface LivingHistory {
  trees: RingTree[];
  agents: LivingAgent[];
  done: LivingDone[];
}

export interface LivingProject {
  key: string;
  name: string;
  /** Trees with work in them now. */
  trees: LivingTree[];
  /** How many open trees have none. */
  quiet: number;
  history: LivingHistory;
}

export interface LivingSub {
  id: string;
  name: string;
  since: number | null;
}

/** What the daemon runs at the top level. */
export interface LivingTop {
  id: string;
  /** `master`: a check of the merged result. `test`: a check no tree owns. */
  kind: "agent" | "session" | "test" | "master";
  name: string;
  hint?: string;
  /** Project key, or null when it belongs to none. */
  project: string | null;
  since: number | null;
  subs: LivingSub[];
}

export interface LivingData {
  projects: LivingProject[];
  top: LivingTop[];
  idleSessions: number;
}

export interface LivingFeed {
  /** The clock the ages were measured with. */
  now: number;
  /** Seconds since the oldest part of the picture was read; null when there is no picture. */
  age: number | null;
  /** The daemon is not there. */
  down: boolean;
  sources: Record<string, RingSource>;
  /** Absent until a first picture exists; projects and agents may arrive before the trees. */
  data?: LivingData;
}

/** Where the picture is zoomed: nothing is the overview. */
export interface LivingRoute {
  project?: string;
  tree?: string;
  /** With `tree`; `root` is the main line. */
  branch?: string;
  /** The time window; absent is the last 24 hours. */
  range?: "3d" | "all";
  /** Page of the folded lines: absent is the first, 1 the second. */
  page?: number;
}

export type { RingBranch, RingTree };
