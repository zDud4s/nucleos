import { fireEvent, screen, waitFor, within } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { renderWithRouter } from "../../test/harness";
import type { BlockingResponse, WaitingItem } from "./blockingModel";
import { WaitingProto } from "./WaitingProto";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../../data/client", async (original) => ({
  ...(await original<typeof import("../../data/client")>()),
  ...daemon,
}));

const flow = vi.hoisted(() => ({
  fitView: vi.fn(),
  setCenter: vi.fn(),
  zoom: 1,
  initialized: true,
  viewportInitialized: true,
  flowNodes: [],
  props: {} as { edges?: { source: string; target: string; data: { blocked: boolean } }[] },
  renders: [],
}));
vi.mock("@xyflow/react", async (original) =>
  (await import("../../fleet/xyflow-stand-in")).standIn(await original<typeof import("@xyflow/react")>(), flow),
);

const item = (over: Partial<WaitingItem> & Pick<WaitingItem, "family" | "id" | "title">): WaitingItem => ({
  blocks: "nothing",
  since: "2026-12-14T10:00:00Z",
  project_id: null,
  chat_id: null,
  run_id: null,
  tree_id: null,
  node_id: null,
  decision_ids: [],
  ...over,
});

const blocking: BlockingResponse = {
  items: [
    item({ family: "proposals", id: "5", title: "git push", blocks: "run", run_id: 41 }),
    item({ family: "vcs_owner_merges", id: "7", title: "merge a into b", blocks: "merge", decision_ids: ["land-owner-7-x"] }),
  ],
  machine_answers: [{ family: "asks", id: "q1", answered_by: "judge", answer: "deny", title: "rm cache", at: "2026-12-14T09:00:00Z" }],
};

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiFetch.mockImplementation(async (path: string) => {
    if (path === "/waiting/blocking") return blocking;
    if (path === "/proposals") return [{ id: 5, kind: "action-approval", run_id: 41 }];
    if (path === "/trees/overview") {
      return {
        trees: [
          { id: "t1", title: "first", state: "open", waiting: [{ decision_id: "land-owner-7-x", node_id: "n", branch: null }] },
          { id: "t2", title: "second", state: "open", waiting: [] },
        ],
      };
    }
    if (path === "/trees/t1") return { id: "t1", waiting_after: null };
    if (path === "/trees/t2") return { id: "t2", waiting_after: { tree: "t1" } };
    throw new Error(`unexpected ${path}`);
  });
});

const openPanel = async () => {
  renderWithRouter(<WaitingProto />, { initialPath: "/waiting" });
  fireEvent.click(await screen.findByRole("button", { name: "What unblocks" }));
};

describe("WaitingProto", () => {
  it("reads nothing until it is opened", async () => {
    renderWithRouter(<WaitingProto />, { initialPath: "/waiting" });
    await screen.findByRole("button", { name: "What unblocks" });
    expect(daemon.apiFetch).not.toHaveBeenCalled();
  });

  it("draws what each item blocks, queued trees included", async () => {
    await openPanel();
    const graph = await screen.findByTestId("flow");
    await waitFor(() => expect(within(graph).getByText("second")).toBeTruthy());
    expect(within(graph).getByText("run #41 · slot held")).toBeTruthy();
    expect(within(graph).getByText("merge waiting")).toBeTruthy();
    // The queued tree is a neutral dependency; what the item holds is blocked.
    expect(flow.props.edges?.map((e) => [e.target, e.data.blocked])).toEqual([
      ["vcs_owner_merges:7>direct", true],
      ["vcs_owner_merges:7>after:t2", false],
      ["proposals:5>direct", true],
    ]);
  });

  it("draws continue without the action as a run that goes on and reject as one that ends", async () => {
    await openPanel();
    fireEvent.click(await screen.findByRole("button", { name: /git push/ }));
    const list = await screen.findByRole("list", { name: "Answers to git push" });
    const run = (name: string) => list.querySelector(`[data-outcome="${name}"]`)!;
    expect(run("continue").getAttribute("data-run")).toBe("continues");
    expect(run("continue").querySelector("[data-link]")).not.toBeNull();
    expect(run("reject").getAttribute("data-run")).toBe("ends");
    expect(run("reject").querySelector("[data-link]")).toBeNull();
  });

  it("says when a machine answered, and which", async () => {
    await openPanel();
    const list = await screen.findByRole("list", { name: "Answered by a machine" });
    expect(within(list).getByText("rm cache")).toBeTruthy();
    expect(within(list).getByText("judge")).toBeTruthy();
  });
});
