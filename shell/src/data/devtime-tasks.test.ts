import { describe, expect, it } from "vitest";
import { barBox, CAUSES, devtimeMetricsPath, devtimeOverridePath, devtimeTasksPath, laneOrder, type TaskSpan } from "./devtime-tasks";

const span = (lane: string): TaskSpan => ({ lane, kind: "tool", started_ms: 0, ended_ms: 1, waste: null, confidence: "exact" });

describe("devtime-tasks paths", () => {
  it("scopes by project and keeps the window", () => {
    expect(devtimeMetricsPath(undefined, 30)).toBe("/analytics/devtime/metrics?days=30");
    expect(devtimeTasksPath("p 1", 7)).toBe("/projects/p%201/analytics/devtime/tasks?days=7");
    expect(devtimeOverridePath("s/1")).toBe("/analytics/devtime/tasks/s%2F1/overrides");
  });
});

describe("gantt geometry", () => {
  it("places a bar as a percentage of the task and clamps it", () => {
    expect(barBox({ started_ms: 25, ended_ms: 75 }, 0, 100)).toEqual({ left: 25, width: 50 });
    expect(barBox({ started_ms: -10, ended_ms: 200 }, 0, 100)).toEqual({ left: 0, width: 100 });
  });

  it("never draws an invisible bar and survives a zero-length task", () => {
    expect(barBox({ started_ms: 5, ended_ms: 5 }, 0, 0).width).toBeGreaterThan(0);
  });

  it("puts main first and the subagent lanes by name", () => {
    expect(laneOrder([span("agent:b"), span("bg:x"), span("main"), span("agent:a")])).toEqual(["main", "agent:a", "agent:b", "bg:x"]);
  });
});

describe("cause vocabulary", () => {
  it("is the spec's closed list", () => {
    expect([...CAUSES]).toEqual(["spec_gap", "scope_creep", "gate_skip", "infra", "taste"]);
  });
});
