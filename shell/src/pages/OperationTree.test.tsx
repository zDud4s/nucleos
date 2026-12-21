// §spec diagramas-vivos: what Operação's tree layers took over from the retired Trees page.
import { cleanup, fireEvent, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));
vi.mock("../data/system", () => ({ useProjects: () => ({ data: [] }) }));
vi.mock("../diagrams/common/useOps", () => ({
  useOpsLive: () => ({ snapshot: null, recent: [], store: undefined, seq: 0 }),
  useOpsSnapshot: () => ({ snapshot: null }),
}));

import { ApiRefusal } from "../data/client";
import type { Briefing, Tree } from "../data/trees";
import { renderWithRouter } from "../test/harness";
import { Operation } from "./Operation";

const FENCE =
  "Branch api changed files outside its declared paths [src/a.rs]: src/b.rs, src/c.rs. Move that change to the branch that owns those paths";

// Tip wraps its child in a span with role="button", so match the real <button>.
function realButton(root: Pick<typeof screen, "getAllByRole">, name: string | RegExp): HTMLElement {
  const found = root.getAllByRole("button", { name }).find((el) => el.tagName === "BUTTON");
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
    if (path === "/journal/seen" || path.startsWith("/decisions/") || path.endsWith("/abandon") || path.endsWith("/queue_move")) return undefined;
    throw new Error(`unexpected ${path}`);
  });
}

const openTree = () => renderWithRouter(<Operation />, { initialPath: "/operation?tree=t1" });
const openTrees = () => renderWithRouter(<Operation />, { initialPath: "/operation?layer=trees" });
const post = (body: object) => ({ method: "POST", body: JSON.stringify(body) });
/** Past ConfirmButton's dwell, so the second click confirms. */
const dwell = () => new Promise((resolve) => setTimeout(resolve, 350));

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiText.mockReset();
  localStorage.clear();
});
afterEach(cleanup);

const jobOf = (id: string, project: string | null) => ({
  id,
  root_node_id: "r",
  project_id: project,
  feature_branch: `spec/${id}`,
  state: "running",
  waiting_after: null,
  manifest: { branches: {} },
  pending_starts: [],
  open_decisions: [],
});
// The room draws a tree as a circle keyed `it-<id>`.
const circle = (id: string) => document.querySelector(`g[data-key="it-${id}"]`);

describe("Operation trees by project", () => {
  const serveProjects = () => {
    serve([tree(), tree({ id: "t2", title: "Tidy docs" })]);
    const base = daemon.apiFetch.getMockImplementation()!;
    daemon.apiFetch.mockImplementation(async (path: string) => {
      if (path === "/trees/t1") return jobOf("t1", "nucleos");
      if (path === "/trees/t2") return jobOf("t2", null);
      return base(path);
    });
  };

  it("offers each tree's project, or that it has none, in the filter", async () => {
    serveProjects();
    await openTrees();
    await screen.findByRole("option", { name: "no project" });
    expect(screen.getByRole("option", { name: "nucleos" })).toBeTruthy();
  });

  it("filters the trees by project, including those with none", async () => {
    serveProjects();
    await openTrees();
    await screen.findByRole("option", { name: "no project" });
    await waitFor(() => expect(circle("t1")).not.toBeNull());
    fireEvent.change(screen.getByRole("combobox", { name: "Project" }), { target: { value: "no project" } });
    await waitFor(() => expect(circle("t1")).toBeNull());
    expect(circle("t2")).not.toBeNull();
  });
});

describe("Operation trees layer", () => {
  it("draws a circle for each open tree and none for a finished one", async () => {
    serve([tree(), tree({ id: "t2", title: "Done tree", state: "finished" })]);
    await openTrees();
    await waitFor(() => expect(circle("t1")).not.toBeNull());
    expect(circle("t2")).toBeNull();
  });

  it("marks a tree waiting for you", async () => {
    serve([waitingTree]);
    await openTrees();
    await waitFor(() => expect(circle("t1")?.textContent).toContain("waiting"));
  });

  it("opens the briefing, lists who waits, and marks it Seen", async () => {
    serve([waitingTree]);
    await openTrees();
    fireEvent.click(await screen.findByRole("button", { name: "Briefing" }));

    const wait = await screen.findByTestId("briefing-wait-t1");
    expect(within(wait).getByText("Fix login has been waiting for you for 17h")).toBeTruthy();
    expect(screen.getByText("2 trees finished")).toBeTruthy();

    fireEvent.click(realButton(screen, "Seen"));
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalledWith("/journal/seen", post({ snapshot_id: 7 })));
  });
});

describe("Operation tree layer", () => {
  it("shows the cost and the three owner sentences of a branch", async () => {
    serve([tree()]);
    await openTree();
    const branch = await screen.findByTestId("branch-t1-api");
    expect(screen.getByText("3 runs · $1.20")).toBeTruthy();
    expect(within(branch).getByText("Let people sign in again")).toBeTruthy();
    expect(within(branch).getByText("Fixed the token refresh")).toBeTruthy();
    expect(within(branch).getByText("Sessions no longer expire early")).toBeTruthy();
    expect(within(branch).getByText("Journal (1)")).toBeTruthy();
  });

  it("says a branch is not closed while its sentences are null", async () => {
    const open = tree();
    open.branches[0] = { ...open.branches[0], purpose: null, what_it_did: null, what_changes_for_you: null };
    serve([open]);
    await openTree();
    expect(await screen.findByText("Not closed yet")).toBeTruthy();
  });

  it("shows how long a waiting tree has waited and authorizes by widening the paths", async () => {
    serve([waitingTree]);
    await openTree();
    const parked = await screen.findByRole("region", { name: "Waiting for you" });
    expect(within(parked).getByText("Fix login has been waiting for you for 17h")).toBeTruthy();

    fireEvent.click(realButton(within(parked), "Widen"));
    // Armed by the first click, the choice names what it will do and is sent by the second.
    fireEvent.click(realButton(within(parked), /^Widen/));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith(
        "/decisions/d1",
        post({ answer: "widen", widen_paths: ["src/b.rs", "src/c.rs"] }),
      ),
    );
  });

  it("answers the parked question in free text", async () => {
    serve([waitingTree]);
    await openTree();
    fireEvent.change(await screen.findByRole("textbox", { name: "Your answer" }), {
      target: { value: "Leave those files alone" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Answer" }));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/decisions/d1", post({ answer: "Leave those files alone" })),
    );
  });

  it("moves a queued tree to the front, and offers it for no running tree", async () => {
    const queued = tree();
    queued.state = "queued";
    queued.branches[0] = { ...queued.branches[0], state: "queued" };
    serve([queued]);
    await openTree();
    fireEvent.click(await screen.findByRole("button", { name: "Move to front" }));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/trees/t1/queue_move", post({ to: "front" })),
    );
    cleanup();

    serve([tree()]);
    await openTree();
    await screen.findByRole("button", { name: "Abandon" });
    expect(screen.queryByRole("button", { name: "Move to front" })).toBeNull();
  });

  it("opens the branch diff from View diff", async () => {
    serve([waitingTree]);
    daemon.apiText.mockResolvedValue("diff --git a/x b/x\n--- a/x\n+++ b/x\n@@ -1 +1 @@\n-old\n+new\n");
    await openTree();
    const parked = await screen.findByRole("region", { name: "Waiting for you" });
    fireEvent.click(within(parked).getByRole("button", { name: "View diff" }));
    await waitFor(() => expect(daemon.apiText).toHaveBeenCalledWith("/trees/t1/diff?branch=api"));
    expect(await screen.findByRole("dialog", { name: "Diff: api" })).toBeTruthy();
  });

  it("abandons only after the confirm", async () => {
    serve([tree()]);
    await openTree();
    fireEvent.click(await screen.findByRole("button", { name: "Abandon" }));
    expect(daemon.apiFetch).not.toHaveBeenCalledWith("/trees/t1/abandon", expect.anything());

    await dwell();
    fireEvent.click(screen.getByRole("button", { name: "Abandon tree" }));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith(
        "/trees/t1/abandon",
        post({ reason: "abandoned by owner", force: false }),
      ),
    );
  });

  it("forces past live branches only after a second confirm", async () => {
    serve([tree()]);
    const served = daemon.apiFetch.getMockImplementation()!;
    daemon.apiFetch.mockImplementation(async (path: string, init?: { body?: string }) => {
      if (path === "/trees/t1/abandon" && init?.body?.includes('"force":false')) {
        throw new ApiRefusal(409, "conflict", "tree job t1 has live branches (api); pass force to abandon anyway");
      }
      return served(path, init);
    });
    await openTree();
    fireEvent.click(await screen.findByRole("button", { name: "Abandon" }));
    await dwell();
    fireEvent.click(screen.getByRole("button", { name: "Abandon tree" }));

    fireEvent.click(await screen.findByRole("button", { name: "Abandon anyway" }));
    await dwell();
    fireEvent.click(screen.getByRole("button", { name: "Abandon with live branches" }));
    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith(
        "/trees/t1/abandon",
        post({ reason: "abandoned by owner", force: true }),
      ),
    );
  });
});
