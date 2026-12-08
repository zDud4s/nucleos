import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor, within } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { WaitingQueue } from "./WaitingQueue";
import type { Proposal } from "../data/system";
import type { VcsRequestSummary } from "../data/waiting";
import { daemonFetch, daemonState, proposal, renderApp, renderWithRouter } from "../test/harness";

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiText.mockReset();
  daemon.probeHealth.mockReset();
  daemon.probeHealth.mockResolvedValue(true);
  daemon.apiText.mockResolvedValue("daemon running");
  localStorage.clear();
});

/* ------------------------------------------------------------ the daemon -- */

interface QueueWorld {
  approvals: Proposal[];
  vcs: VcsRequestSummary[];
}

function vcsRow(overrides: Partial<VcsRequestSummary> = {}): VcsRequestSummary {
  return {
    id: 61,
    op: "push",
    project_id: "alpha",
    repo_key: "alpha:main",
    origin: "job",
    status: "awaiting_owner",
    created_at: "2026-08-17T09:00:00Z",
    ...overrides,
  };
}

/**
 * The queues' routes, every other one empty. `Waiting.test.tsx` holds the full table and the
 * cards' own behaviour; this suite is about the queue page around them.
 */
function queueFetch(world: QueueWorld): (path: string, init?: RequestInit) => Promise<unknown> {
  const shared = daemonFetch(daemonState());
  return async (path, init) => {
    if (init?.method !== undefined && init.method !== "GET") return await shared(path, init);
    switch (path) {
      case "/proposals":
        return world.approvals;
      case "/vcs/requests":
      case "/waiting/git":
        return world.vcs;
      case "/browser/sessions":
      case "/proposals/team-actions":
      case "/proposals/recruits":
      case "/team-actions":
      case "/contacts/merges":
      case "/fleet/exclusions/requests":
      case "/decisions?status=open":
      case "/decisions?status=closed":
      case "/decisions?status=answered":
        return [];
      case "/areas":
        return [];
      default:
        return await shared(path, init);
    }
  };
}

function renderQueue(queue: string, search = "") {
  return renderWithRouter(<WaitingQueue queue={queue} />, { initialPath: `/waiting/${queue}${search}` });
}

const APPROVALS = [
  proposal({ id: 11, project_id: "alpha", tool_name: "Bash" }),
  proposal({ id: 12, project_id: "beta", tool_name: "Write" }),
  proposal({ id: 13, project_id: "alpha", tool_name: "Write" }),
  proposal({ id: 14, project_id: "beta", tool_name: "Bash" }),
];

/* ------------------------------------------------------------- the page -- */

describe("WaitingQueue - one queue in full", () => {
  it("lists every item of the queue as a card, past the summary's cap", async () => {
    daemon.apiFetch.mockImplementation(queueFetch({ approvals: APPROVALS, vcs: [] }));

    await renderQueue("approvals");

    expect(await screen.findByRole("heading", { level: 1, name: "Action approvals" })).toBeDefined();
    for (const id of [11, 12, 13, 14]) {
      expect(await screen.findByText(`approval #${id}`)).toBeDefined();
    }
    // Cards, so the decisions are here.
    expect(screen.getAllByRole("button", { name: "Approve" }).length).toBeGreaterThanOrEqual(4);
    // And no other queue's section.
    expect(screen.queryByRole("list", { name: "Git queue" })).toBeNull();
  });

  it("shows the git queue in full", async () => {
    daemon.apiFetch.mockImplementation(
      queueFetch({ approvals: APPROVALS, vcs: [61, 62, 63, 64].map((id) => vcsRow({ id })) }),
    );

    await renderQueue("git");

    expect(await screen.findByRole("heading", { level: 1, name: "Git queue" })).toBeDefined();
    for (const id of [61, 62, 63, 64]) {
      expect(await screen.findByText(`push #${id}`)).toBeDefined();
    }
    expect(screen.queryByText("approval #11")).toBeNull();
  });

  it("has a way back to Waiting that keeps the project", async () => {
    daemon.apiFetch.mockImplementation(queueFetch({ approvals: APPROVALS, vcs: [] }));

    await renderQueue("approvals", "?project=alpha");

    const back = await screen.findByRole("link", { name: /Waiting$/ });
    expect(back.getAttribute("href")).toBe("/waiting?project=alpha");
    // The project narrows the queue too, and says so.
    expect(await screen.findByText("approval #11")).toBeDefined();
    expect(screen.queryByText("approval #12")).toBeNull();
    expect(screen.getByText(/^Only alpha\./)).toBeDefined();
  });

  it("the way back is plain /waiting when no project is chosen", async () => {
    daemon.apiFetch.mockImplementation(queueFetch({ approvals: APPROVALS, vcs: [] }));

    await renderQueue("approvals");

    const back = await screen.findByRole("link", { name: /Waiting$/ });
    expect(back.getAttribute("href")).toBe("/waiting");
  });

  it("says so for a queue that does not exist, and still offers the way back", async () => {
    daemon.apiFetch.mockImplementation(queueFetch({ approvals: [], vcs: [] }));

    await renderQueue("nonsense");

    expect(await screen.findByRole("heading", { level: 1, name: "Unknown queue" })).toBeDefined();
    expect(screen.getByRole("link", { name: /Waiting$/ }).getAttribute("href")).toBe("/waiting");
  });
});

describe("WaitingQueue - filters", () => {
  it("a kind narrows the cards and is kept in the location", async () => {
    daemon.apiFetch.mockImplementation(queueFetch({ approvals: APPROVALS, vcs: [] }));

    const { router } = await renderQueue("approvals");

    await screen.findByText("approval #14");
    const kind = screen.getByRole("combobox", { name: "Kind" });
    fireEvent.change(kind, { target: { value: "Write" } });

    await waitFor(() => expect(screen.queryByText("approval #11")).toBeNull());
    expect(screen.getByText("approval #12")).toBeDefined();
    expect(screen.getByText("approval #13")).toBeDefined();
    expect(screen.queryByText("approval #14")).toBeNull();
    expect((router.state.location.search as Record<string, unknown>).kind).toBe("Write");
    // The header says how many of how many.
    expect(screen.getByText("2 of 4")).toBeDefined();
  });

  it("reads the filters from the location, so a filtered queue can be linked to", async () => {
    daemon.apiFetch.mockImplementation(queueFetch({ approvals: APPROVALS, vcs: [] }));

    await renderQueue("approvals", "?group=beta");

    expect(await screen.findByText("approval #12")).toBeDefined();
    expect(screen.getByText("approval #14")).toBeDefined();
    expect(screen.queryByText("approval #11")).toBeNull();
    expect(screen.queryByText("approval #13")).toBeNull();
    const group = screen.getByRole("combobox", { name: "Tree or project" }) as HTMLSelectElement;
    expect(group.value).toBe("beta");
  });

  it("an age filter keeps only what has waited that long", async () => {
    const fresh = new Date(Date.now() - 5 * 60 * 1000).toISOString();
    daemon.apiFetch.mockImplementation(
      queueFetch({
        approvals: [
          proposal({ id: 21, created_at: "2026-01-01T09:00:00Z" }),
          proposal({ id: 22, created_at: fresh }),
        ],
        vcs: [],
      }),
    );

    await renderQueue("approvals", "?age=1h");

    expect(await screen.findByText("approval #21")).toBeDefined();
    expect(screen.queryByText("approval #22")).toBeNull();
    const bar = screen.getByRole("combobox", { name: "Age" }) as HTMLSelectElement;
    expect(within(bar).getByRole("option", { name: "Over 1 hour" })).toBeDefined();
    expect(bar.value).toBe("1h");
  });
});

describe("WaitingQueue - the route", () => {
  it("is registered under /waiting/$queue", async () => {
    daemon.apiFetch.mockImplementation(queueFetch({ approvals: [], vcs: [vcsRow({ id: 61 })] }));

    // The whole app, once: a stubbed destination would prove nothing about the real tree.
    const { router } = await renderApp({ initialPath: "/waiting/git" });

    expect(await screen.findByRole("heading", { level: 1, name: "Git queue" })).toBeDefined();
    expect(router.state.location.pathname).toBe("/waiting/git");
  });
});
