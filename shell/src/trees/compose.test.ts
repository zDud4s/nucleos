import { describe, expect, it } from "vitest";
import { briefingLines, costText, gatesText, kindLabel, plural, waitText, waitingLine } from "./compose";
import type { Briefing } from "./types";

export function briefing(overrides: Partial<Briefing> = {}): Briefing {
  return {
    window: { from: "2026-11-28T00:00:00Z", to: "2026-11-29T00:00:00Z", defaulted: true },
    counts: { finished: 0, merge_ready: 0, waiting: 0, failed: 0, brakes: 0, runs: 3 },
    finished: [],
    merge_ready: [],
    failed: [],
    waiting: [],
    brakes: { plan_limit: 0, breaker: 0, hourly_cap: 0, daily_cap: 0, other: 0, total: 0 },
    spend: { usd: 1.5, runs: 3, unmeasured_runs: 0, by_origin: [{ origin: "tree", runs: 3, usd: 1.5, unmeasured_runs: 0 }] },
    ...overrides,
  };
}

describe("compose", () => {
  it("pluralizes by count", () => {
    expect(plural(1, "tree")).toBe("1 tree");
    expect(plural(2, "tree")).toBe("2 trees");
  });

  it("shortens waits", () => {
    expect(waitText(5)).toBe("under a minute");
    expect(waitText(720)).toBe("12 min");
    expect(waitText(3 * 3600)).toBe("3 h");
    expect(waitText(3 * 86400)).toBe("3 d");
    expect(waitingLine({ wait_secs: 7200 })).toBe("Waiting on you for 2 h");
  });

  it("marks cost with unpriced runs and gates only when some ran", () => {
    expect(costText({ usd: 0.994, unmeasured_runs: 0 })).toBe("$0.99");
    expect(costText({ usd: 2, unmeasured_runs: 1 })).toBe("$2.00+");
    expect(gatesText({ total: 0, green: 0 })).toBeNull();
    expect(gatesText({ total: 4, green: 3 })).toBe("3/4 green");
  });

  it("labels journal kinds", () => {
    expect(kindLabel("branch_started")).toBe("Branch started");
  });

  it("leaves empty briefing sections out and always ends with the spend", () => {
    expect(briefingLines(briefing()).map((l) => l.text)).toEqual(["Spent $1.50 · 3 runs (tree 3)"]);
  });

  it("composes lines from the structured sections", () => {
    const line = { tree_id: "t1", title: "Shell trees", has_title: true, at: "x", sentence: "s" };
    const lines = briefingLines(
      briefing({
        merge_ready: [line],
        finished: [line, { ...line, tree_id: "t2", title: "Other" }],
        waiting: [
          {
            tree_id: "t3", title: "Journal", has_title: true, decision_id: "d1", branch: null, since: "x",
            wait_secs: 7200, wait_human: "2 h", question: "q", open_decisions: 1, sentence: "s",
          },
        ],
        brakes: { plan_limit: 0, breaker: 2, hourly_cap: 0, daily_cap: 0, other: 0, total: 2 },
      }),
    ).map((l) => l.text);
    expect(lines).toContain("1 tree ready to merge: Shell trees");
    expect(lines).toContain("1 tree finished: Other");
    expect(lines).toContain("Journal is waiting on you for 2 h");
    expect(lines).toContain("Brakes: breaker 2×");
  });
});
