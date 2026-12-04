import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { renderWithRouter } from "../test/harness";
import { Trees } from "./Trees";
import type { TreeOverview } from "./types";

const entry = { id: 1, tree_job_id: "t1", branch: "b", node_id: null, seq: 1, at: "2026-11-29T10:00:00Z", kind: "branch_started", author: "agent", text: "Started the screen", payload: null };

function tree(overrides: Partial<TreeOverview> = {}): TreeOverview {
  return {
    id: "t1",
    title: "Shell trees",
    title_is_fallback: false,
    purpose: "Show the trees",
    state: "running",
    created_at: "2026-11-28T10:00:00Z",
    cost: { runs: 2, usd: 1.234, unmeasured_runs: 0 },
    waiting_on_owner: true,
    waiting: [
      {
        decision_id: "d1", since: "2026-11-29T08:00:00Z", wait_secs: 7200, wait_human: "2 h",
        question: "Widen the fence to shell/src/app/nav.ts?", is_widen_request: true, branch: "shell-trees", node_id: null,
      },
    ],
    branches: [
      {
        name: "shell-trees", state: "running", node_id: null, purpose: "Build the screen", what_it_did: "Wrote the cards",
        what_changes_for_you: "A Trees page appears",
        gates: { total: 4, green: 3, last_status: "red", last_at: null, last_failure: "tsc failed" },
        timeline: [entry],
      },
    ],
    timeline: [],
    ...overrides,
  };
}

beforeEach(() => {
  daemon.apiFetch.mockReset();
});

describe("Trees", () => {
  it("shows the title, the wait, the cost and the three sentences", async () => {
    daemon.apiFetch.mockResolvedValue({ trees: [tree()] });
    await renderWithRouter(<Trees />, { initialPath: "/trees" });

    expect(await screen.findByText("Shell trees")).toBeTruthy();
    expect(screen.getByText("Waiting on you for 2 h")).toBeTruthy();
    expect(screen.getByText("$1.23")).toBeTruthy();
    expect(screen.getByText("Build the screen")).toBeTruthy();
    expect(screen.getByText("Wrote the cards")).toBeTruthy();
    expect(screen.getByText("A Trees page appears")).toBeTruthy();
    expect(screen.getByText("3/4 green")).toBeTruthy();
    expect(daemon.apiFetch).toHaveBeenCalledWith("/trees/overview");
  });

  it("authorizes a widen request by answering the decision with widen", async () => {
    daemon.apiFetch.mockResolvedValue({ trees: [tree()] });
    await renderWithRouter(<Trees />, { initialPath: "/trees" });

    fireEvent.click(await screen.findByRole("button", { name: "Authorize" }));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/tree-decisions/d1/answer", {
        method: "POST",
        body: JSON.stringify({ answer: "widen" }),
      }),
    );
  });

  it("offers no Authorize for a question that is not a widen request", async () => {
    const t = tree();
    t.waiting[0] = { ...t.waiting[0]!, is_widen_request: false };
    daemon.apiFetch.mockResolvedValue({ trees: [t] });
    await renderWithRouter(<Trees />, { initialPath: "/trees" });

    await screen.findByText("Waiting on you for 2 h");
    expect(screen.queryByRole("button", { name: "Authorize" })).toBeNull();
  });

  it("opens the journal timeline of a branch", async () => {
    daemon.apiFetch.mockResolvedValue({ trees: [tree()] });
    await renderWithRouter(<Trees />, { initialPath: "/trees" });

    fireEvent.click(await screen.findByRole("button", { name: /Timeline/ }));
    expect(await screen.findByText("Started the screen")).toBeTruthy();
    expect(screen.getByText("Branch started")).toBeTruthy();
  });

  it("says so when there are no trees", async () => {
    daemon.apiFetch.mockResolvedValue({ trees: [] });
    await renderWithRouter(<Trees />, { initialPath: "/trees" });
    expect(await screen.findByText("No trees yet.")).toBeTruthy();
  });
});
