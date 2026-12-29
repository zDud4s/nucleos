/**
 * The feed of the "8 Ring" diagram: the same shape the prototype bridge served on GET /state.
 *
 * Every time is in epoch seconds. Inside `data`, the value {@link NOW_MARK} means "at this moment":
 * the drawing side substitutes its own clock, so a picture that did not change stays equal.
 */

/** Sentinel for "now" inside {@link RingData}. */
export const NOW_MARK = -1;

export type RingGroup = "working" | "stuck" | "quiet";

/** Testing, Building, Fixing, Waiting. */
export type RingSegmentKind = "T" | "B" | "F" | "W";

/** `[start, end, kind]`, non-overlapping, oldest first. */
export type RingSegment = [number, number, RingSegmentKind];

/** `[at, verdict]` of one check verdict (`"green"`, `"red"`, ...), oldest first. */
export type RingVerdict = [number, string];

export interface RingBranch {
  /** Branch key in the tree's manifest; `"root"` is the main line. */
  key: string;
  /** Parent branch key, `null` for the root. */
  parent: string | null;
  name: string;
  /** Manifest state: `queued`, `building`, `gating`, `fixing`, `parked`, `merged`, `dropped`, ... */
  state: string;
  t0: number | null;
  t1: number | null;
  segs: RingSegment[];
  gates: RingVerdict[];
  group: RingGroup;
  /** The sentence about the branch ("Testing, 2nd try"). */
  text: string;
  /** `[first, last]` of the current red streak, or `null`. */
  bad: [number, number] | null;
  /** Start of the latest live check or agent run on the branch, or `null`. */
  live: number | null;
  done: boolean;
}

export interface RingTree {
  id: string;
  name: string;
  t0: number;
  group: RingGroup;
  text: string;
  segs: RingSegment[];
  /** Start of the live work, only while `group` is `working`. */
  live: number | null;
  /** Only for a stuck tree. */
  gates: RingVerdict[] | null;
  /** Only for a stuck tree. */
  bad: [number, number] | null;
  last: number;
  kids: RingBranch[];
  /** Its records are not all read yet: a stretch without work is not known to be idle. */
  partial?: boolean;
}

export type RingNodeKind = "project" | "tree" | "branch" | "check" | "source";

/** One light or hub of the network. Which optional fields exist depends on `kind`. */
export interface RingNode {
  /** `p`, `t:<tree>`, `b:<tree>/<branch>`, `c:<unit>`, `r:<run>`, `s:<spec>`, `k:<ticket>`. */
  id: string;
  kind: RingNodeKind;
  name: string;
  last: number;
  /** `tree` and `branch`. */
  group?: RingGroup;
  /** `tree` and `branch`. */
  text?: string;
  /** `branch`: the id of its tree node. */
  tree?: string;
  /** `branch`. */
  merged?: boolean;
  /** `check`: the id of the node it runs on. `p` means master. */
  on?: string;
  /** `check`: the test group, or `null`. */
  part?: string | null;
}

export type RingLinkKind = "tree" | "branch" | "base" | "check" | "fixes" | "spec" | "ticket" | "waits";

export interface RingLink {
  a: string;
  b: string;
  kind: RingLinkKind;
}

export interface RingNet {
  counts: Record<RingGroup, number>;
  nodes: RingNode[];
  links: RingLink[];
}

export type RingSpanKind = "test" | "check" | "agent";

/**
 * One thing running right now. Each has a `check` node in the network, except on `p` with `where`
 * `"Other"` or `"Agent"`: not known to be master, so listed here but lighting nothing.
 */
export interface RingSpan {
  /** `"p"`, a tree id, or `"<tree>/<branch>"`. */
  place: string;
  k: RingSpanKind;
  /** The test group, or `""`. */
  g: string;
  /** Start time, or `null` when no record says. */
  a: number | null;
  /**
   * Empty inside a tree. On `p`: `"Master"` (a check of the merged result), `"Other"` (a check of a
   * worktree no tree owns) or `"Agent"` (an agent run that belongs to no tree).
   */
  where: string;
}

export interface RingData {
  net: RingNet;
  metro: { trees: RingTree[] };
  agents: { spans: RingSpan[] };
}

export interface RingSource {
  /** Seconds since the last good read, or `null` when none ever succeeded. */
  age: number | null;
  error: string | null;
}

export interface RingFeed {
  /** Version of `data`; unchanged while the picture is the same. */
  v: string;
  /** The clock the ages were measured with. */
  now: number;
  /** Age of the picture (oldest of its sources), or `null` when there is no whole picture. */
  age: number | null;
  /** The daemon is not there. */
  down: boolean;
  /** By source name: `checks`, `agents`, `trees`, `tree detail`, `check history`, `agent detail`, `picture`. */
  sources: Record<string, RingSource>;
  fixture: boolean;
  /** Absent until a first picture exists. */
  data?: RingData;
}
