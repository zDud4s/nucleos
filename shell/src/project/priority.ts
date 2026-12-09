/**
 * Which one thing the workspace leads with.
 *
 * Every screen answers *is everything all right?* first and exceptions dominate while the normal
 * disappears, so the top of the page depends on state; this decides which state.
 *
 * Pure, no React, so the ladder reads and ties test without a daemon.
 *
 * It deliberately does NOT decide how loud the answer looks: the page renders the same sections
 * in the same order whatever comes back, and only the weight of the top changes, so panels do not
 * move under a reader when a proposal lands.
 */

/** Every concern that can lead, strongest first. Calm is not one — it is what is left. */
export const CONCERN_ORDER = [
  "kill-switch",
  "budget-paused",
  "proposal-waiting",
  "gate-failed",
  "run-interrupted",
  "workflow-drift",
] as const;

export type ConcernKind = (typeof CONCERN_ORDER)[number] | "calm" | "unknown";

/**
 * What the shell knows about a project right now.
 *
 * Flat booleans and counts rather than raw API rows, so the ladder does not change when a route
 * grows a field.
 */
export interface ProjectConcerns {
  /** The machine-wide switch. Nothing autonomous starts anywhere while it is on. */
  killSwitch: boolean;
  /** The budget is holding work — a ceiling reached, not a failure. */
  budgetPaused: boolean;
  /** Decisions waiting on a person in this project. */
  openProposals: number;
  /**
   * Gates that failed and were not rescued.
   *
   * A failure a rescue already picked up is being dealt with; one nobody has
   * picked up is waiting for a person and does not know it.
   */
  failedGatesWithoutRescue: number;
  /** Runs that stopped without finishing and without being asked to. */
  interruptedRuns: number;
  /** This project's workflow differs from the bundle it references. */
  workflowDrift: boolean;
}

export interface LeadingConcern {
  kind: ConcernKind;
  /**
   * How many, when the concern is a count of things.
   *
   * `null` for the ones that are a state rather than a quantity — the kill
   * switch is on or off, and a `0` beside it would read as a count of zero
   * rather than as "this does not count".
   */
  count: number | null;
}

/**
 * The one concern that leads, or calm, or nothing known yet.
 *
 * `null` in means the shell has not been told anything about this project yet,
 * and the answer is `unknown` rather than `calm`. They render differently and
 * they must: calm is a measurement, and an app that reports a measurement it has
 * not taken is worse than one that admits it is still reading.
 */
export function leadingConcern(concerns: ProjectConcerns | null): LeadingConcern {
  if (concerns === null) return { kind: "unknown", count: null };

  if (concerns.killSwitch) return { kind: "kill-switch", count: null };
  if (concerns.budgetPaused) return { kind: "budget-paused", count: null };
  if (concerns.openProposals > 0) {
    return { kind: "proposal-waiting", count: concerns.openProposals };
  }
  if (concerns.failedGatesWithoutRescue > 0) {
    return { kind: "gate-failed", count: concerns.failedGatesWithoutRescue };
  }
  if (concerns.interruptedRuns > 0) {
    return { kind: "run-interrupted", count: concerns.interruptedRuns };
  }
  if (concerns.workflowDrift) return { kind: "workflow-drift", count: null };
  return { kind: "calm", count: null };
}

/**
 * Which tone the top of the page takes.
 *
 * Named after the token, not the feeling, so a restyle happens in one place. `calm` and `unknown`
 * have no tone: neither is an exception, and the normal disappears rather than being drawn quietly.
 */
export function toneFor(kind: ConcernKind): string | null {
  switch (kind) {
    case "kill-switch":
      return "danger";
    case "budget-paused":
      return "paused";
    case "proposal-waiting":
      return "pending";
    case "gate-failed":
      return "danger";
    case "run-interrupted":
      return "paused";
    case "workflow-drift":
      return "info";
    default:
      return null;
  }
}
