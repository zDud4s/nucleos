import { describe, expect, it } from "vitest";
import type { StateMachine } from "../../data/project-states";
import { branchMachine, layoutMachine } from "./machine";

const step = (from: string, to: string) => ({ from, to, function: null, path: "x.rs", line: 1 });

const branches: StateMachine = {
  table: "branch",
  column: "state",
  states: ["building", "gating", "merged"],
  transitions: [step("building", "gating"), step("gating", "merged"), step("gating", "building"), step("*", "gating")],
};
const runs: StateMachine = { table: "runs", column: "status", states: ["running"], transitions: [] };

describe("branchMachine", () => {
  it("picks the machine that reads like a branch, and none otherwise", () => {
    expect(branchMachine([runs, branches])).toBe(branches);
    expect(branchMachine([runs])).toBeNull();
  });

  it("lays states out by distance from an entry and skips the pseudo states", () => {
    const layout = layoutMachine(branches);
    expect(layout.states.map((s) => s.name)).toEqual(["building", "gating", "merged"]);
    expect(layout.edges).toHaveLength(3);
    const [building, gating, merged] = layout.states;
    expect(building.x).toBeLessThan(gating.x);
    expect(gating.x).toBeLessThan(merged.x);
  });
});
