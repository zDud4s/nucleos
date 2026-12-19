import { describe, expect, it, vi } from "vitest";

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn() }));
vi.mock("./client", async (original) => ({
  ...(await original<typeof import("./client")>()),
  ...daemon,
}));

import {
  isQueuedTree,
  moveTreeToFront,
  type Tree,
  composeBrakes,
  composeBriefing,
  composeCost,
  composeWaiting,
  composeWindow,
  type Briefing,
} from "./trees";

const empty: Briefing = {
  window: { from: "2026-11-27T00:00:00Z", to: "2026-11-28T00:00:00Z", defaulted: true },
  counts: { finished: 0, merge_ready: 0, waiting: 0, failed: 0, brakes: 0, runs: 0 },
  finished: [],
  merge_ready: [],
  failed: [],
  waiting: [],
  brakes: { plan_limit: 0, breaker: 0, hourly_cap: 0, daily_cap: 0, other: 0, total: 0 },
  spend: { usd: 0, runs: 0, unmeasured_runs: 0 },
};

describe("moving a queued tree to the front", () => {
  const base: Tree = {
    id: "t1",
    title: "T",
    has_title: true,
    purpose: null,
    state: "running",
    created_at: "2026-11-27T00:00:00Z",
    waiting: null,
    cost: { runs: 0, usd: 0, unmeasured_runs: 0 },
    branches: [],
  };
  const branch = (state: string) => ({
    name: "a", state, node_id: null, purpose: null, what_it_did: null, what_changes_for_you: null,
    journal: [], gates: [],
  });

  it("posts the front move to the tree's queue_move", async () => {
    daemon.apiFetch.mockResolvedValue(undefined);
    await moveTreeToFront("t/1");
    expect(daemon.apiFetch).toHaveBeenCalledWith("/trees/t%2F1/queue_move", {
      method: "POST",
      body: JSON.stringify({ to: "front" }),
    });
  });

  it("calls a tree queued when its state or all its branches say so, never a running one", () => {
    expect(isQueuedTree({ ...base, state: "queued" })).toBe(true);
    expect(isQueuedTree({ ...base, state: "open", branches: [branch("queued")] })).toBe(true);
    expect(isQueuedTree({ ...base, branches: [branch("queued")] })).toBe(false);
    expect(isQueuedTree({ ...base, state: "open", branches: [branch("queued"), branch("green")] })).toBe(false);
  });
});

describe("composing the sentences", () => {
  it("prices a tree and counts the runs it could not price apart", () => {
    expect(composeCost({ runs: 1, usd: 0.5, unmeasured_runs: 0 })).toBe("1 run · $0.50");
    expect(composeCost({ runs: 4, usd: 2, unmeasured_runs: 2 })).toBe("4 runs · $2.00 · 2 unmeasured");
  });

  it("says who waits and for how long", () => {
    expect(composeWaiting("Fix login", "17h")).toBe("Fix login has been waiting for you for 17h");
  });

  it("names only the brake causes that fired", () => {
    expect(
      composeBrakes({ plan_limit: 2, breaker: 1, hourly_cap: 0, daily_cap: 0, other: 0, total: 3 }),
    ).toBe("3 brakes: 2 plan limit, 1 breaker");
  });

  it("leaves out empty parts of a briefing", () => {
    expect(composeBriefing(empty)).toEqual(["No runs in this window"]);
    const busy: Briefing = {
      ...empty,
      counts: { ...empty.counts, finished: 1, waiting: 2 },
      spend: { usd: 1.5, runs: 3, unmeasured_runs: 1 },
    };
    expect(composeBriefing(busy)).toEqual([
      "1 tree finished",
      "2 waiting for you",
      "3 runs · $1.50 · 1 unmeasured",
    ]);
  });

  it("labels a defaulted window as the last day", () => {
    expect(composeWindow(empty.window)).toBe("Last 24 hours");
  });
});
