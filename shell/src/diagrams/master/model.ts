/**
 * The pure half of the D4 "Master" diagram (design spec, D4 and traps 6, 7, 11): which state the
 * post-merge gate is in, what the red commit strip holds, and how well the culprit is proved.
 *
 * The state NAMES drawn on screen are never listed here as a skeleton: the skeleton is whatever
 * `GET /map/states` extracts from the code. This file only says which of those names the daemon's
 * data points at, and the view marks itself stale when that name is not in the extracted machine.
 */
import type { PostgateState } from "../../data/projects";
import type { StateMachine } from "../../data/project-states";

/** The extractor names an enum machine `(table = enum name, column = "enum")`. */
export const MACHINE_TABLE = "PostgateState";

export function findPostgateMachine(machines: StateMachine[] | undefined): StateMachine | undefined {
  return machines?.find((m) => m.table === MACHINE_TABLE && m.column === "enum");
}

export type Verdict = "green" | "red" | "inconclusive";

export interface ProbeRecord {
  sha: string;
  verdict: Verdict;
}

/**
 * `GET /projects/{id}/rules`'s `postgate`, with the fields only this view reads. Every extra is
 * optional because the shell can be newer than the daemon: `undefined` means "not told", never "no".
 */
export type PostgateData = PostgateState & {
  state?: string;
  probes?: ProbeRecord[];
  probe_sha?: string | null;
  covered_sha?: string | null;
  held?: string | null;
  last_attempted?: string | null;
  reported_sha?: string | null;
  revert_requested?: boolean;
  revert_sha?: string | null;
  fix_branch?: string | null;
};

/** `FlakeCheck`, `flake_check` and `flake-check` are one state. */
export function stateKey(name: string): string {
  return name.replace(/[^a-z0-9]/gi, "").toLowerCase();
}

/** The label of an extracted state: the snake_case the spec and the daemon speak. */
export function stateLabel(name: string): string {
  return name.replace(/([a-z0-9])([A-Z])/g, "$1_$2").toLowerCase();
}

export function isRed(pg: PostgateData): boolean {
  return pg.red_since !== null || pg.phase !== null || Boolean(pg.reported_sha);
}

/** The state the gate is in, in the spec's words. */
export function currentState(pg: PostgateData): string {
  // The daemon's own answer wins; the reading below is for a daemon that does not send one.
  if (pg.state !== undefined) return pg.state;
  if (pg.phase === "flake_check") return "flake_check";
  if (pg.phase === "bisect") return pg.probe_sha ? "probe" : "bisect";
  if (isRed(pg)) {
    if (pg.fix_branch) return "fix_branch";
    if (pg.revert_sha) return "reverted";
    if (pg.revert_requested) return "reverting";
    return "reported";
  }
  if (pg.running !== null) return "running";
  if (pg.held) return "held";
  if (pg.covered_sha && (pg.last_attempted == null || pg.last_attempted === pg.covered_sha)) return "covered";
  return pg.last_green === null ? "idle" : "green";
}

/**
 * Traps 6 and 7: when the daemon does not say whether the tip was covered or the run held back, a
 * "green" or "idle" answer may be either, and the view has to say so rather than look certain.
 */
export function blindSpot(pg: PostgateData): string | null {
  const state = currentState(pg);
  if (state !== "green" && state !== "idle") return null;
  const unknown: string[] = [];
  if (pg.covered_sha === undefined) unknown.push("covered");
  if (pg.held === undefined) unknown.push("held");
  return unknown.length === 0 ? null : unknown.join(" or ");
}

export type CommitMark = "green" | "red" | "inconclusive" | "running" | "covered" | "unmeasured";

export interface Commit {
  sha: string;
  /** What this commit is in the incident: "last green", "red since", "probe", "tip". */
  roles: string[];
  mark: CommitMark;
  culprit: boolean;
  candidate: boolean;
}

/**
 * `last_green … red_since … probes … tip`. Probes are in the order they were measured: the daemon
 * serves no commit order, so the strip does not pretend to know one.
 */
export function commitStrip(pg: PostgateData): Commit[] {
  const commits: Commit[] = [];
  const add = (sha: string | null | undefined, role: string, mark: CommitMark) => {
    if (!sha) return;
    const found = commits.find((c) => c.sha === sha);
    if (found) {
      if (!found.roles.includes(role)) found.roles.push(role);
      if (found.mark === "unmeasured") found.mark = mark;
      return;
    }
    commits.push({
      sha,
      roles: [role],
      mark,
      culprit: sha === pg.culprit,
      candidate: pg.candidates.includes(sha),
    });
  };

  add(pg.last_green, "last green", "green");
  add(pg.red_since, "red since", "red");
  for (const probe of pg.probes ?? []) add(probe.sha, "probe", probe.verdict);
  add(pg.culprit, "culprit", "unmeasured");
  for (const sha of pg.candidates) add(sha, "candidate", "unmeasured");

  const tip = pg.running ?? pg.covered_sha ?? pg.last_attempted ?? pg.red_sha ?? pg.last_green;
  if (tip) {
    const mark: CommitMark =
      tip === pg.running ? "running" : tip === pg.covered_sha ? "covered" : tip === pg.red_sha ? "red" : "unmeasured";
    add(tip, "tip", mark);
    // The tip closes the strip even when it is also an earlier commit of it.
    const index = commits.findIndex((c) => c.sha === tip);
    commits.push(...commits.splice(index, 1));
  }
  return commits;
}

export type ProofKind = "measured" | "elimination" | "unknown";

export interface Proof {
  kind: ProofKind;
  inconclusive: number;
  text: string;
}

/** Trap 11: a culprit found only by elimination can still be reverted, so say how it was found. */
export function proofQuality(pg: PostgateData): Proof | null {
  if (pg.culprit === null && pg.candidates.length === 0) return null;
  if (pg.probes === undefined) {
    return { kind: "unknown", inconclusive: 0, text: "proof unknown: the daemon does not serve the probes" };
  }
  const inconclusive = pg.probes.filter((p) => p.verdict === "inconclusive").length;
  const measured =
    pg.culprit !== null &&
    (pg.culprit === pg.red_sha || pg.probes.some((p) => p.sha === pg.culprit && p.verdict === "red"));
  const tail = inconclusive === 0 ? "" : `, ${inconclusive} inconclusive`;
  return measured
    ? { kind: "measured", inconclusive, text: `red measured on the culprit${tail}` }
    : { kind: "elimination", inconclusive, text: `by elimination, never measured red${tail}` };
}
