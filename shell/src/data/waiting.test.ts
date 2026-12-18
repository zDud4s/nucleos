// @vitest-environment node
import { describe, expect, it } from "vitest";
import { countWaitingDecisions, sumWaitingCount } from "./waiting";

describe("countWaitingDecisions", () => {
  it("the queue's arithmetic is the seven decision lists", () => {
    expect(
      countWaitingDecisions({
        wheel: undefined,
        approvals: undefined,
        teamActions: undefined,
        recruits: undefined,
        merges: undefined,
        exclusions: undefined,
        git: undefined,
      }),
    ).toBeUndefined();
    expect(
      countWaitingDecisions({
        wheel: undefined,
        approvals: undefined,
        teamActions: [],
        recruits: undefined,
        merges: undefined,
        exclusions: undefined,
        git: undefined,
      }),
    ).toBe(0);
    expect(
      countWaitingDecisions({
        wheel: [{}],
        approvals: [{}, {}],
        teamActions: [],
        recruits: [{}],
        merges: [],
        exclusions: [{}],
        git: [{ status: "escalated" }, { status: "blocked" }, { status: "succeeded" }],
      }),
    ).toBe(7);
  });

  it("counts only git rows that want a person", () => {
    expect(
      countWaitingDecisions({
        wheel: [], approvals: [], teamActions: [], recruits: [], merges: [], exclusions: [],
        git: [{ status: "escalated" }, { status: "blocked" }, { status: "succeeded" }, { status: "failed" }],
      }),
    ).toBe(2);
  });

  it("does not add parked runs, which are the run side of an action approval", () => {
    expect(
      countWaitingDecisions({
        wheel: [], approvals: [{}], teamActions: [], recruits: [], merges: [], exclusions: [], git: [],
      }),
    ).toBe(1);
  });
});

describe("sumWaitingCount", () => {
  const none = {
    wheel: null,
    approvals: null,
    team_actions: null,
    recruits: null,
    merges: null,
    exclusions: null,
    git: null,
  };

  it("is no answer when every list failed, as with no list at all", () => {
    expect(sumWaitingCount(none)).toBeUndefined();
  });

  it("sums what was counted and treats a failed list as nothing", () => {
    expect(sumWaitingCount({ ...none, approvals: 2, git: 1, merges: 0 })).toBe(3);
  });

  it("takes the daemon's de-duplicated total, never the overlapping legacy fields", () => {
    // `git` already holds the owner merges and `approvals` the parked run's proposal.
    expect(sumWaitingCount({ ...none, approvals: 2, git: 3, merges: 1, total: 4 })).toBe(4);
    expect(sumWaitingCount({ ...none, git: 2, total: 0 })).toBe(0);
  });

  it("is no answer when the daemon could not total (a partial sum would lie)", () => {
    expect(sumWaitingCount({ ...none, approvals: 2, total: null })).toBeUndefined();
  });
});
