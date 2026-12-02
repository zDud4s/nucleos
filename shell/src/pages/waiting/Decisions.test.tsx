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
  it("groups by spec and tree, and has no bulk action", async () => {
    renderSection();
    await screen.findByTestId("owner-decision-d1");
    expect(screen.queryAllByText(/spec-x/).length).toBeGreaterThan(0);
    expect(screen.queryAllByText(/tree-a/).length).toBeGreaterThan(0);
    expect(screen.queryByRole("button", { name: /accept all|answer all|every|bulk/i })).toBeNull();
  });

  it("filters by kind", async () => {
    renderSection();
    await screen.findByTestId("owner-decision-d1");
    fireEvent.click(screen.getByRole("button", { name: "Spec" }));
    expect(screen.queryByTestId("owner-decision-d1")).toBeNull();
    expect(screen.queryByTestId("owner-decision-sq-1")).not.toBeNull();
  });

  it("accepts a proposal as the answer", async () => {
    renderSection();
    const row = await screen.findByTestId("owner-decision-sq-1");
    fireEvent.click(within(row).getByRole("button", { name: 'Accept: "Option A"' }));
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
    expect(within(notice).queryByRole("textbox")).toBeNull();
    const fence = screen.getByTestId("owner-decision-f1");
    expect(within(fence).queryByRole("button", { name: "Widen paths" })).not.toBeNull();
    expect(within(screen.getByTestId("owner-decision-d1")).queryByRole("button", { name: "Widen paths" })).toBeNull();
  });

  it("puts long text behind a disclosure", async () => {
    renderSection();
    const row = await screen.findByTestId("owner-decision-long");
    expect(within(row).queryByText("Full text")).not.toBeNull();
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
