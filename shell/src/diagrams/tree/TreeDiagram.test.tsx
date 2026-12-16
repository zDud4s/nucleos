import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn() }));
vi.mock("../../data/client", async (original) => ({
  ...(await original<typeof import("../../data/client")>()),
  ...daemon,
}));

import { renderWithRouter } from "../../test/harness";
import { createOpsStore } from "../common/opsStore";
import { TreeDiagram } from "./TreeDiagram";

const job = {
  id: "t1",
  root_node_id: "r",
  project_id: "p",
  feature_branch: "spec/x",
  state: "running",
  waiting_after: null,
  manifest: { branches: { api: { name: "api", state: "parked", node_id: "a" } } },
  pending_starts: [],
  open_decisions: [{ id: "d1", branch: "api", node_id: "a", question: "Which token?" }],
  ladder: { api: { fixes: 4, fix_cap: 4, rescued: true } },
};

const nodes = {
  root_id: "r",
  nodes: [
    { id: "r", parent_id: null, depth: 0, kind: "root", title: "goal", status: "active" },
    { id: "a", parent_id: "r", depth: 1, kind: "leaf", title: "api", status: "active" },
  ],
};

let machines: unknown[] = [];
let observed: string[] | null = null;

let entries: unknown[] = [];
let liveRuns: { id: number }[] = [];

beforeEach(() => {
  entries = [];
  liveRuns = [];
  daemon.apiText.mockReset();
  daemon.apiText.mockResolvedValue("");
  machines = [];
  observed = null;
  daemon.apiFetch.mockReset();
  daemon.apiFetch.mockImplementation(async (path: string) => {
    if (path === "/trees/t1") return job;
    if (path === "/trees/t1/journal") return { entries };
    if (path.startsWith("/runs?live=true")) return liveRuns;
    if (path.startsWith("/nodes/tree/r")) return nodes;
    if (path.startsWith("/projects/p/map/states/live")) {
      const entity = { kind: "tree_branch", tables: ["manifest"], observed, counts: [], edges: [], instances: [] };
      return { hours: 24, seq: 0, entities: observed === null ? [] : [entity] };
    }
    if (path.startsWith("/projects/p/map/states")) return { root: "/x", files_read: 1, machines };
    if (path.startsWith("/decisions/")) return undefined;
    throw new Error(`unexpected ${path}`);
  });
});

async function open(onViewDiff = vi.fn()) {
  const view = await renderWithRouter(
    <TreeDiagram
      treeId="t1"
      cost={{ runs: 3, usd: 1.2, unmeasured_runs: 0 }}
      store={createOpsStore()}
      onViewDiff={onViewDiff}
    />,
    { initialPath: "/operation" },
  );
  fireEvent.click(await screen.findByRole("button", { name: "Node api: decision" }));
  return view;
}

describe("the living tree", () => {
  it("draws the ladder as five ticks and waves for the parked question", async () => {
    const { container } = await open();
    expect(container.querySelectorAll("[data-tick]").length).toBe(5);
    expect(container.querySelector("[data-waves]")).not.toBeNull();
    const panel = screen.getByRole("region", { name: "Node api" });
    expect(within(panel).getByText("attempt 4/4 → park")).toBeTruthy();
  });

  it("answers the parked question inline", async () => {
    await open();
    fireEvent.change(screen.getByRole("textbox", { name: "Your answer" }), { target: { value: "the new one" } });
    fireEvent.click(screen.getByRole("button", { name: "Answer" }));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/decisions/d1", {
        method: "POST",
        body: JSON.stringify({ answer: "the new one" }),
      }),
    );
  });

  it("opens the branch diff from the node", async () => {
    const onViewDiff = vi.fn();
    await open(onViewDiff);
    fireEvent.click(screen.getByRole("button", { name: "View diff" }));
    expect(onViewDiff).toHaveBeenCalledWith("api");
  });

  it("draws no machine when none was extracted", async () => {
    await open();
    expect(screen.getByText("State machine not extracted")).toBeTruthy();
    expect(screen.queryByRole("img", { name: "Branch state machine" })).toBeNull();
  });

  it("lights the current state in the extracted machine", async () => {
    machines = [
      {
        table: "manifest",
        column: "state",
        states: ["gating", "parked", "merged"],
        transitions: [{ from: "gating", to: "parked", function: "f", path: "p", line: 1 }],
      },
    ];
    const { container } = await open();
    await waitFor(() => expect(container.querySelector('[data-lit="true"]')).not.toBeNull());
    expect(container.querySelector('[data-lit="true"]')?.getAttribute("data-machine-state")).toBe("parked");
  });

  it("shows the parked question and its cause without a click", async () => {
    await renderWithRouter(
      <TreeDiagram
        treeId="t1"
        cost={{ runs: 3, usd: 1.2, unmeasured_runs: 0 }}
        store={createOpsStore()}
        onViewDiff={vi.fn()}
      />,
      { initialPath: "/operation" },
    );
    const panel = await screen.findByRole("region", { name: "Node api" });
    expect(within(panel).getByText("Which token?")).toBeTruthy();
    expect(within(panel).getByText("decision")).toBeTruthy();
  });

  it("draws one time axis that ends at now", async () => {
    const { container } = await open();
    for (const mark of ["1m", "10m", "1h", "1d"]) {
      expect(container.querySelector(`[data-mark="${mark}"]`)).not.toBeNull();
    }
    expect(within(screen.getByRole("group", { name: "Tree map" })).getByText("now")).toBeTruthy();
  });

  it("greys a machine state never seen in the project's data", async () => {
    machines = [
      {
        table: "manifest",
        column: "state",
        states: ["gating", "parked", "merged"],
        transitions: [{ from: "gating", to: "parked", function: "f", path: "p", line: 1 }],
      },
    ];
    observed = ["gating", "parked"];
    const { container } = await open();
    await waitFor(() => expect(container.querySelector("[data-never-observed]")).not.toBeNull());
    const never = container.querySelectorAll("[data-never-observed]");
    expect(never.length).toBe(1);
    expect(never[0].getAttribute("data-machine-state")).toBe("merged");
    expect(never[0].textContent).toContain("nunca observado");
  });

  it("pauses and resumes the motion", async () => {
    await open();
    fireEvent.click(screen.getByRole("button", { name: "Pause motion" }));
    expect(screen.getByRole("button", { name: "Resume motion" })).toBeTruthy();
  });
});

describe("the living tree's node runs", () => {
  const fact = (kind: string, run_id: number, cost_usd?: number) => ({ node_id: "a", kind, payload: { run_id, cost_usd } });

  it("sums the cost of the node's ended runs", async () => {
    entries = [fact("run_opened", 1), fact("run_closed", 1, 0.5), fact("run_opened", 2), fact("run_closed", 2, 1)];
    await open();
    expect(await screen.findByText("2 runs · $1.50")).toBeTruthy();
    expect(screen.queryByRole("button", { name: "Stop api" })).toBeNull();
  });

  it("stops the node's running run only after the confirm", async () => {
    entries = [fact("run_opened", 7)];
    liveRuns = [{ id: 7 }];
    await open();
    fireEvent.click(await screen.findByRole("button", { name: "Stop api" }));
    fireEvent.click(screen.getByRole("button", { name: "No" }));
    expect(daemon.apiText).not.toHaveBeenCalled();
    fireEvent.click(screen.getByRole("button", { name: "Stop api" }));
    fireEvent.click(screen.getByRole("button", { name: "Yes" }));
    await waitFor(() => expect(daemon.apiText).toHaveBeenCalledWith("/runs/7/cancel", { method: "POST" }));
  });

  it("offers no stop for a run that is no longer live", async () => {
    entries = [fact("run_opened", 7)];
    await open();
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalledWith(expect.stringContaining("/runs?live=true")));
    expect(screen.queryByRole("button", { name: "Stop api" })).toBeNull();
  });
});
