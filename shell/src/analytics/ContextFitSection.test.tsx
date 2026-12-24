import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { daemonFetch, daemonState, renderWithRouter, type DaemonState } from "../test/harness";
import type { ContextFitReport, TreeContextFit } from "../data/context-fit";
import { AnalyticsView } from "./AnalyticsView";

beforeEach(() => {
  daemon.apiFetch.mockReset();
});

/** Mount the whole view and pick the Context fit section; paths under a `failing` prefix throw. */
async function mount(state: DaemonState, failing: string[] = []) {
  const answer = daemonFetch(state);
  daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
    if (failing.some((prefix) => path.startsWith(prefix))) throw new Error("down");
    return answer(path, init);
  });
  await renderWithRouter(<AnalyticsView />);
  fireEvent.click(await screen.findByRole("button", { name: "Context fit" }));
}

const FIXTURE: ContextFitReport = {
  days: 7,
  nodes: 42,
  by_verdict: { under: 3, over: 5, split: 2, fit: 32 },
  by_layer: [{ layer: "core", under: 1, over: 2, split: 0, fit: 10 }],
  recent: [
    {
      node_id: "node-a",
      tree_id: "tree-1",
      layer: "core",
      verdicts: ["over"],
      evidence: [{ signal: "o2", value: 0.55, threshold: 0.4 }],
      given: {},
      used: {},
      rules_version: 1,
      computed_at: "2026-11-12T10:00:00Z",
    },
  ],
};

describe("ContextFitSection", () => {
  it("shows the verdict totals, the layer table and the evidence of a non-fit node", async () => {
    await mount(daemonState({ contextFit: FIXTURE }));
    const region = await screen.findByRole("region", { name: "Context fit" });
    await waitFor(() => expect(within(region).queryByText("Loading context fit")).toBeNull());
    expect(within(region).getByText("too little context")).toBeTruthy();
    expect(within(region).getByText("32")).toBeTruthy();
    const layers = within(region).getByRole("table", { name: "Context fit by layer" });
    expect(within(layers).getByText("core")).toBeTruthy();
    const recent = within(region).getByRole("table", { name: "Recent nodes that did not fit" });
    expect(within(recent).getByText("node-a")).toBeTruthy();
    expect(within(recent).getByText("Over")).toBeTruthy();
    expect(within(recent).getByText("o2 0.55 vs 0.4")).toBeTruthy();
  });

  it("shows the initial-context median and the autonomy rate the criteria read", async () => {
    await mount(
      daemonState({
        contextFit: {
          ...FIXTURE,
          criteria: {
            initial_context: { leaves: 4, median: 2000 },
            autonomy: { terminated: 5, without_intervention: 3, rate: 0.6 },
          },
        },
      }),
    );
    const region = await screen.findByRole("region", { name: "Context fit" });
    expect(await within(region).findByText("2000")).toBeTruthy();
    expect(within(region).getByText("tokens, over 4 leaves")).toBeTruthy();
    expect(within(region).getByText("60%")).toBeTruthy();
    expect(within(region).getByText("3 of 5 finished")).toBeTruthy();
  });

  it("shows the aggregate and the node cards of a tree", async () => {
    const answer = daemonFetch(daemonState({ contextFit: FIXTURE }));
    const tree: TreeContextFit = {
      tree_id: "tree-1",
      nodes: [{ ...FIXTURE.recent[0], node_id: "leaf-b", given: { pointers: 3 }, used: { files_read: 7 } }],
      aggregate: {
        tree_id: "tree-1",
        nodes: 4,
        fit: 3,
        under: 0,
        over: 1,
        split: 0,
        fit_fraction: 0.75,
        under_fraction: 0,
        over_fraction: 0.25,
        split_fraction: 0,
        tokens: 4000,
        tokens_per_node: 1000,
        worst_node: { node_id: "leaf-c", verdicts: ["over"], signals: ["o2"] },
        initial_context: { leaves: 3, median: 900 },
        autonomy: { finished: true, without_intervention: true },
      },
    };
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) =>
      path === "/trees/tree-1/context-fit" ? tree : answer(path, init),
    );
    await renderWithRouter(<AnalyticsView />);
    fireEvent.click(await screen.findByRole("button", { name: "Context fit" }));
    const cards = await screen.findByRole("table", { name: "Node cards of this tree" });
    expect(within(cards).getByText("leaf-b")).toBeTruthy();
    expect(within(cards).getByText("pointers 3")).toBeTruthy();
    expect(within(cards).getByText("files_read 7")).toBeTruthy();
    expect(screen.getByText("75%")).toBeTruthy();
    expect(screen.getByText("leaf-c")).toBeTruthy();
    expect(screen.getByText("4000 tokens in the tree")).toBeTruthy();
  });

  it("also sits next to development time", async () => {
    const answer = daemonFetch(daemonState({ contextFit: FIXTURE }));
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => answer(path, init));
    await renderWithRouter(<AnalyticsView />);
    fireEvent.click(await screen.findByRole("button", { name: "Development time" }));
    expect(await screen.findByRole("region", { name: "Context fit" })).toBeTruthy();
  });

  it("says so when no node was measured", async () => {
    await mount(daemonState());
    expect(await screen.findByText("No tree nodes measured yet")).toBeTruthy();
  });

  it("is an error note with a retry when the route is down", async () => {
    await mount(daemonState(), ["/analytics/context-fit"]);
    expect(await screen.findByText(/Could not read context fit/)).toBeTruthy();
    expect(screen.getByRole("button", { name: "Try again" })).toBeTruthy();
  });
});
