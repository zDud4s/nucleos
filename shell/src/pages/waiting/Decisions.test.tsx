import { describe, expect, it, vi, beforeEach } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const apiFetch = vi.fn();
vi.mock("../../data/client", async (original) => ({
  ...(await original<typeof import("../../data/client")>()),
  apiFetch: (...args: unknown[]) => apiFetch(...args),
}));

import { parseOwnerDecision, useAutoHandledDecisions, useOwnerDecisions } from "../../data/owner-decisions";
import { DecisionsSection } from "./Decisions";
import { reading } from "./reading";

const AT = "2026-11-04T10:00:00+00:00";
const FENCE_Q =
  "Branch b1 changed files outside its declared paths [core/src/**]: shell/src/a.tsx, shell/src/b.ts. Move that change to the branch that owns those paths, or have the parent widen this branch's paths.";

const open = [
  { id: "d1", tree_id: "tree-a", node_id: "node-a", question: "Line 1", at: AT, status: "open", kind: "decision" },
  { id: "pending-1", tree_id: "tree-a", node_id: "node-b", question: "Gate log", at: AT, status: "open", kind: "notice" },
  { id: "sq-1", origin: "spec_question", subject: "spec-x", question: "Which one?", at: AT, status: "open", kind: "decision", proposed_answer: "Option A", citation: JSON.stringify({ spec_path: "specs/x.md", section: "2", quote: "use A" }) },
  { id: "f1", tree_id: "tree-b", node_id: "n", question: FENCE_Q, at: AT, status: "open", kind: "decision" },
  { id: "long", tree_id: "tree-c", node_id: "n", question: "a\nb\nc\nd\ne", at: AT, status: "open", kind: "decision" },
];

const handled = [
  { id: "d9", tree_id: "tree-a", question: "Old", at: AT, status: "closed", closed_by: "rule:stale", closed_reason: "Branch already merged", closed_at: AT, citation: JSON.stringify({ spec_path: "specs/x.md", section: "3", quote: "merged is done" }) },
];

function Harness() {
  const decisions = useOwnerDecisions();
  const auto = useAutoHandledDecisions();
  return <DecisionsSection view={reading(decisions)} handled={auto.data ?? []} />;
}

function renderSection() {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={queryClient}>
      <Harness />
    </QueryClientProvider>,
  );
}

beforeEach(() => {
  apiFetch.mockReset();
  apiFetch.mockImplementation(async (path: string) => {
    if (path.startsWith("/decisions?status=open")) return open;
    if (path.startsWith("/decisions?status=closed")) return handled;
    if (path.startsWith("/decisions?status=answered")) return [];
    return undefined;
  });
});

describe("DecisionsSection", () => {
  it("groups by spec and tree, offering a bulk accept only where there are proposals", async () => {
    renderSection();
    await screen.findByRole("button", { name: "tree-a (2)" });
    expect(screen.queryByRole("button", { name: "spec-x (1)" })).not.toBeNull();
    // Open by default: the page is the list, so the rows are there without a click.
    expect(screen.queryByTestId("owner-decision-d1")).not.toBeNull();
    expect(screen.getByRole("button", { name: "tree-a (2)" }).getAttribute("aria-expanded")).toBe("true");
    // Only spec-x has a proposal.
    expect(screen.getAllByRole("button", { name: /^Accept \d+ proposals?$/ })).toHaveLength(1);
    const accept = screen.getByRole("button", { name: "Accept 1 proposal" });
    expect(accept.parentElement?.closest("button")).toBeNull();
  });

  it("sends nothing when the confirmation is cancelled", async () => {
    renderSection();
    fireEvent.click(await screen.findByRole("button", { name: "Accept 1 proposal" }));
    const dialog = screen.getByRole("dialog");
    expect(within(dialog).queryByText("Which one?")).not.toBeNull();
    expect(within(dialog).queryByText("Option A")).not.toBeNull();
    fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(apiFetch).not.toHaveBeenCalledWith("/decisions/accept-proposals", expect.anything());
  });

  it("accepts the listed proposals and keeps the outcome after the group is gone", async () => {
    let accepted = false;
    apiFetch.mockImplementation(async (path: string) => {
      if (path === "/decisions/accept-proposals") {
        accepted = true;
        return { accepted: 1, skipped: 2, failed: [{ id: "sq-9", reason: "already answered" }] };
      }
      if (path.startsWith("/decisions?status=open")) return accepted ? [] : open;
      return [];
    });
    renderSection();
    fireEvent.click(await screen.findByRole("button", { name: "Accept 1 proposal" }));
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Confirm" }));
    await waitFor(() => expect(screen.queryByTestId("owner-decision-sq-1")).toBeNull());
    expect(apiFetch).toHaveBeenCalledWith("/decisions/accept-proposals", {
      method: "POST",
      body: JSON.stringify({ ids: ["sq-1"] }),
    });
    expect(screen.queryByText("Accepted 1 · Skipped 2 · Failed 1")).not.toBeNull();
    // The failed ids sit behind their own disclosure.
    const failed = screen.getByText("sq-9: already answered");
    expect(failed.closest("[hidden]")).not.toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Failed (1)" }));
    expect(failed.closest("[hidden]")).toBeNull();
  });

  it("filters by kind", async () => {
    renderSection();
    await screen.findByRole("button", { name: "tree-a (2)" });
    fireEvent.click(screen.getByRole("button", { name: "Spec" }));
    expect(screen.queryByRole("button", { name: "tree-a (2)" })).toBeNull();
    expect(screen.queryByRole("button", { name: "spec-x (1)" })).not.toBeNull();
  });

  it("accepts a proposal as the answer", async () => {
    renderSection();
    const row = await screen.findByTestId("owner-decision-sq-1");
    // One line: the proposal is the row's value, its citation on hover.
    expect(within(row).getByText("Option A").getAttribute("title")).toContain('specs/x.md §2 "use A"');
    fireEvent.click(within(row).getByRole("button", { name: "Accept" }));
    await waitFor(() =>
      expect(apiFetch).toHaveBeenCalledWith("/decisions/sq-1", {
        method: "POST",
        body: JSON.stringify({ answer: "Option A" }),
      }),
    );
  });

  it("shows no answer box on a notice, and Widen paths only on a fence park", async () => {
    renderSection();
    const notice = await screen.findByTestId("owner-decision-pending-1");
    expect(within(notice).queryByRole("button", { name: "Answer" })).toBeNull();
    const fence = screen.getByTestId("owner-decision-f1");
    expect(within(fence).queryByRole("button", { name: "Widen paths" })).not.toBeNull();
    expect(within(screen.getByTestId("owner-decision-d1")).queryByRole("button", { name: "Widen paths" })).toBeNull();
  });

  it("shows one line of a long question until it is clicked", async () => {
    renderSection();
    const row = await screen.findByTestId("owner-decision-long");
    expect(row.querySelector("pre")).toBeNull();
    fireEvent.click(within(row).getByRole("button", { name: "a" }));
    expect(row.querySelector("pre")?.textContent).toBe("a\nb\nc\nd\ne");
  });

  it("draws the answer box only after Answer, for that row only, and sends it", async () => {
    renderSection();
    const row = await screen.findByTestId("owner-decision-d1");
    expect(screen.queryByRole("textbox")).toBeNull();
    fireEvent.click(within(row).getByRole("button", { name: "Answer" }));
    expect(screen.getAllByRole("textbox")).toHaveLength(1);
    fireEvent.change(within(row).getByRole("textbox"), { target: { value: " Yes " } });
    fireEvent.click(within(row).getByRole("button", { name: "Send" }));
    await waitFor(() =>
      expect(apiFetch).toHaveBeenCalledWith("/decisions/d1", {
        method: "POST",
        body: JSON.stringify({ answer: "Yes" }),
      }),
    );
  });

  it("lists every decision of a long group, with no paging", async () => {
    const many = Array.from({ length: 45 }, (_, i) => ({
      id: `m${i}`,
      tree_id: "tree-m",
      question: `Question ${i}`,
      at: AT,
      status: "open",
    }));
    apiFetch.mockImplementation(async (path: string) =>
      path.startsWith("/decisions?status=open") ? many : [],
    );
    renderSection();
    await screen.findByRole("button", { name: "tree-m (45)" });
    expect(screen.getAllByTestId(/^owner-decision-/)).toHaveLength(45);
    expect(screen.queryByRole("button", { name: "Show more" })).toBeNull();
  });

  it("labels a group by subject_title, falling back to the subject when absent or empty", async () => {
    const base = { origin: "spec_question", question: "?", at: AT, status: "open" };
    const titled = [
      { ...base, id: "sq-a", subject: "hash-a", subject_title: "2026-12-01-invoices" },
      { ...base, id: "sq-b", subject: "hash-b", subject_title: "" },
      { ...base, id: "sq-c", subject: "hash-c" },
    ];
    apiFetch.mockImplementation(async (path: string) =>
      path.startsWith("/decisions?status=open") ? titled : [],
    );
    renderSection();
    await screen.findByRole("button", { name: "2026-12-01-invoices (1)" });
    expect(screen.queryByRole("button", { name: "hash-b (1)" })).not.toBeNull();
    expect(screen.queryByRole("button", { name: "hash-c (1)" })).not.toBeNull();
    expect(screen.queryByRole("button", { name: "hash-a (1)" })).toBeNull();
  });

  it("lists auto-handled rows and reopens one", async () => {
    renderSection();
    fireEvent.click(await screen.findByText("Auto-handled (1)"));
    const row = await screen.findByTestId("handled-decision-d9");
    expect(within(row).queryByText("Branch already merged")).not.toBeNull();
    fireEvent.click(within(row).getByRole("button", { name: "Reopen" }));
    await waitFor(() =>
      expect(apiFetch).toHaveBeenCalledWith("/decisions/d9/reopen", {
        method: "POST",
        body: JSON.stringify({ by: "shell" }),
      }),
    );
  });
});

describe("parseOwnerDecision", () => {
  it("reads a citation sent as JSON text and ignores a broken one", () => {
    expect(parseOwnerDecision({ id: "a", citation: JSON.stringify({ spec_path: "p", section: "s", quote: "q" }) }).citation?.quote).toBe("q");
    expect(parseOwnerDecision({ id: "a", citation: "{nope" }).citation).toBeNull();
  });
});
