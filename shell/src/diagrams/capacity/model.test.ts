import { describe, expect, it } from "vitest";
import { isOctilinear } from "../common/encoding";
import type { OpsSnapshot, OpsTransition } from "../common/opsTypes";
import { lanePoints, returnPoints } from "./layout";
import { buildLanes, parseHeavy, parsePriorities, returnReason } from "./model";

const snapshot: OpsSnapshot = {
  seq: 10,
  stages: [
    {
      stage: "gate",
      count: 3,
      items: [
        { id: "1", kind: "verify", state: "running" },
        { id: "2", kind: "verify", state: "queued" },
        { id: "3", kind: "verify", state: "queued" },
        { id: "4", kind: "verify", state: "passed" },
      ],
    },
    { stage: "merge", count: 1, items: [{ id: "7", kind: "vcs_request", state: "running" }] },
  ],
};

const row = (over: Partial<OpsTransition>): OpsTransition => ({
  seq: 11,
  entity_kind: "vcs_request",
  id: "7",
  from: "running",
  to: "queued",
  cause: "requeue_after_moved_target",
  run_id: null,
  at: "2026-12-15T00:00:00Z",
  ...over,
});

describe("parseHeavy", () => {
  it("reads status-json", () => {
    const heavy = parseHeavy({
      capacity: 4,
      held_weight: 3,
      queue: 2,
      slots: { total: 4, free: 1 },
      locks: [{ hash: "h", worktree: "C:/x/wt", pid: 1, alive: true, acquired: 100 }],
    });
    expect(heavy).toMatchObject({ total: 4, occupied: 3, queued: 2 });
    expect(heavy?.locks).toHaveLength(1);
  });

  it("is null when there is no ceiling", () => {
    expect(parseHeavy({})).toBeNull();
    expect(parseHeavy(null)).toBeNull();
  });
});

describe("buildLanes", () => {
  it("splits running from queued and drops finished units", () => {
    const { verify, merge } = buildLanes(snapshot);
    expect(verify.running.map((u) => u.id)).toEqual(["1"]);
    expect(verify.queued.map((u) => u.id)).toEqual(["2", "3"]);
    expect(merge.running.map((u) => u.id)).toEqual(["7"]);
  });

  it("orders the queue by priority, keeping the daemon's order without one", () => {
    const priorities = parsePriorities({ stages: [{ items: [{ id: "3", priority: 0 }, { id: "2", priority: 2 }] }] });
    expect(buildLanes(snapshot, [], priorities).verify.queued.map((u) => u.id)).toEqual(["3", "2"]);
  });

  it("marks a unit that came back from running, with its reason", () => {
    const { merge } = buildLanes(snapshot, [row({})]);
    expect(merge.running).toEqual([]);
    expect(merge.queued).toMatchObject([{ id: "7", returned: "target moved" }]);
  });

  it("forgets the return once the unit runs again, and ignores rows the snapshot covers", () => {
    const again = row({ seq: 12, from: "queued", to: "running", cause: "claim" });
    expect(buildLanes(snapshot, [row({}), again]).merge.running).toMatchObject([{ returned: null }]);
    expect(buildLanes(snapshot, [row({ seq: 9 })]).merge.queued).toEqual([]);
  });
});

describe("returnReason", () => {
  it("names the exit codes and infra", () => {
    expect(returnReason("requeue_queue_timeout")).toBe("queue timeout (75)");
    expect(returnReason("exit 76")).toBe("stall (76)");
    expect(returnReason("requeue_infra")).toBe("infra");
    expect(returnReason("requeue_interrupted")).toBe("daemon restart");
    expect(returnReason(null)).toBe("requeued");
  });
});

describe("geometry", () => {
  it("keeps every link octilinear", () => {
    expect(isOctilinear(lanePoints(1))).toBe(true);
    expect(isOctilinear(returnPoints(2, 3))).toBe(true);
  });
});
