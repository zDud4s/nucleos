import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { Trees } from "./Trees";
import type { Briefing, Tree } from "../data/trees";
import { renderWithRouter } from "../test/harness";

const FENCE =
  "Branch api changed files outside its declared paths [src/a.rs]: src/b.rs, src/c.rs. Move that change to the branch that owns those paths";

// Tip wraps its child in a span with role="button", so match the real <button>.
function realButton(root: Pick<typeof screen, "getAllByRole">, name: string): HTMLElement {
  const found = root
    .getAllByRole("button", { name })
    .find((el) => el.tagName === "BUTTON");
  if (!found) throw new Error(`no <button> named ${name}`);
  return found;
}

function tree(overrides: Partial<Tree> = {}): Tree {
  return {
    id: "t1",
    title: "Fix login",
    has_title: true,
    purpose: null,
    state: "running",
    created_at: "2026-11-27T00:00:00Z",
    waiting: null,
    cost: { runs: 3, usd: 1.2, unmeasured_runs: 0 },
    branches: [
      {
        name: "api",
        state: "green",
        node_id: "n1",
        purpose: "Let people sign in again",
        what_it_did: "Fixed the token refresh",
        what_changes_for_you: "Sessions no longer expire early",
        journal: [
          {
            id: 1,
            tree_job_id: "t1",
            branch: "api",
            node_id: "n1",
            seq: 1,
            at: "2026-11-27T10:00:00Z",
            kind: "tried",
            author: "n1",
            text: "Patched the refresh",
            payload: null,
          },
        ],
        gates: [{ status: "green" }],
      },
    ],
    ...overrides,
  };
}

const waitingTree = tree({
  waiting: {
    since: "2026-11-27T12:00:00Z",
    wait_secs: 61_200,
    wait_human: "17h",
    why: FENCE,
    decision_id: "d1",
    branch: "api",
    what_to_do: "Answer: Branch api changed files",
  },
});

const briefing: Briefing = {
  window: { from: "2026-11-27T00:00:00Z", to: "2026-11-28T00:00:00Z", defaulted: false },
  counts: { finished: 2, merge_ready: 1, waiting: 1, failed: 0, brakes: 0, runs: 4 },
  finished: [],
  merge_ready: [],
  failed: [],
  waiting: [
    {
      tree_id: "t1",
      title: "Fix login",
      has_title: true,
      decision_id: "d1",
      branch: "api",
      since: "2026-11-27T12:00:00Z",
      wait_secs: 61_200,
      wait_human: "17h",
      question: FENCE,
    },
  ],
  brakes: { plan_limit: 0, breaker: 0, hourly_cap: 0, daily_cap: 0, other: 0, total: 0 },
  spend: { usd: 2.5, runs: 4, unmeasured_runs: 0 },
};

function serve(trees: Tree[]) {
  daemon.apiFetch.mockImplementation(async (path: string) => {
    if (path === "/journal/trees") return { trees };
    if (path === "/journal/briefing") return { snapshot_id: 7, briefing };
    if (path.startsWith("/decisions/")) return undefined;
    throw new Error(`unexpected ${path}`);
  });
}

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiText.mockReset();
  localStorage.clear();
});

describe("the Trees page", () => {
  it("shows the loading skeleton, never the empty text, while the read is pending", async () => {
    daemon.apiFetch.mockImplementation(() => new Promise(() => {}));
    await renderWithRouter(<Trees />, { initialPath: "/trees" });
    expect(await screen.findByText("Loading trees")).toBeTruthy();
    expect(screen.getByRole("status").getAttribute("aria-busy")).toBe("true");
    expect(screen.queryByText("No trees yet.")).toBeNull();
  });

  it("says there are no trees when the list is empty", async () => {
    serve([]);
    await renderWithRouter(<Trees />, { initialPath: "/trees" });
    expect(await screen.findByText("No trees yet.")).toBeTruthy();
  });

  it("shows the title, the cost and the three owner sentences of a branch", async () => {
    serve([tree()]);
    await renderWithRouter(<Trees />, { initialPath: "/trees" });
    const card = await screen.findByTestId("tree-t1");
    expect(within(card).getByText("Fix login")).toBeTruthy();
    expect(within(card).getByText("3 runs · $1.20")).toBeTruthy();
    expect(within(card).getByText("Let people sign in again")).toBeTruthy();
    expect(within(card).getByText("Fixed the token refresh")).toBeTruthy();
    expect(within(card).getByText("Sessions no longer expire early")).toBeTruthy();
  });

  it("says a branch is not closed while its sentences are null", async () => {
    const open = tree();
    open.branches[0] = { ...open.branches[0], purpose: null, what_it_did: null, what_changes_for_you: null };
    serve([open]);
    await renderWithRouter(<Trees />, { initialPath: "/trees" });
    expect(await screen.findByText("Not closed yet")).toBeTruthy();
  });

  it("shows how long a waiting tree has waited and authorizes by widening the paths", async () => {
    serve([waitingTree]);
    await renderWithRouter(<Trees />, { initialPath: "/trees" });
    const card = await screen.findByTestId("tree-t1");
    expect(within(card).getByText("Waiting for you")).toBeTruthy();
    expect(within(card).getByText("Fix login has been waiting for you for 17h")).toBeTruthy();

    fireEvent.click(realButton(within(card), "Authorize"));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/decisions/d1", {
        method: "POST",
        body: JSON.stringify({ answer: "widen", widen_paths: ["src/b.rs", "src/c.rs"] }),
      }),
    );
  });

  it("opens the branch diff from View diff", async () => {
    serve([waitingTree]);
    daemon.apiText.mockResolvedValue("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n");
    await renderWithRouter(<Trees />, { initialPath: "/trees" });
    const card = await screen.findByTestId("tree-t1");
    fireEvent.click(within(card).getAllByRole("button", { name: "View diff" })[0]);
    await waitFor(() =>
      expect(daemon.apiText).toHaveBeenCalledWith("/trees/t1/diff?branch=api"),
    );
    expect(await screen.findByRole("dialog", { name: "Diff: api" })).toBeTruthy();
  });

  it("opens the briefing, lists who waits, and marks it Seen", async () => {
    serve([waitingTree]);
    await renderWithRouter(<Trees />, { initialPath: "/trees" });
    await screen.findByTestId("tree-t1");
    fireEvent.click(screen.getByRole("button", { name: "Briefing" }));

    const wait = await screen.findByTestId("briefing-wait-t1");
    expect(within(wait).getByText("Fix login has been waiting for you for 17h")).toBeTruthy();
    expect(screen.getByText("2 trees finished")).toBeTruthy();

    fireEvent.click(realButton(screen, "Seen"));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/journal/seen", {
        method: "POST",
        body: JSON.stringify({ snapshot_id: 7 }),
      }),
    );
  });
});
