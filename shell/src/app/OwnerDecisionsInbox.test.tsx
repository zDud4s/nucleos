import { describe, expect, it, vi, beforeEach } from "vitest";
import { QueryClient, QueryClientProvider } from "@tanstack/react-query";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const apiFetch = vi.fn();
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  apiFetch: (...args: unknown[]) => apiFetch(...args),
}));

import { OwnerDecisionsInbox } from "./OwnerDecisionsInbox";

const open = [
  { id: "d1", tree_id: "tree-a", node_id: "node-a", question: "Line 1\nLine 2", at: "2026-11-04T10:00:00+00:00", status: "open", answer: null, kind: "decision" },
  { id: "pending-1", tree_id: "tree-a", node_id: "node-b", question: "Gate log", at: "2026-11-04T10:00:00+00:00", status: "open", answer: null, kind: "notice" },
  { id: "d2", tree_id: "tree-a", node_id: "node-c", question: "Closed one", at: "2026-11-04T10:00:00+00:00", status: "closed", answer: null, kind: "decision" },
];

function renderInbox(onOpen: () => void = () => undefined) {
  const queryClient = new QueryClient({ defaultOptions: { queries: { retry: false } } });
  return render(
    <QueryClientProvider client={queryClient}>
      <OwnerDecisionsInbox onOpen={onOpen} />
    </QueryClientProvider>,
  );
}

beforeEach(() => {
  apiFetch.mockReset();
  apiFetch.mockImplementation(async () => open);
});

describe("OwnerDecisionsInbox", () => {
  it("badges only the open, answerable decisions", async () => {
    renderInbox();
    const badge = await screen.findByRole("button", { name: /decisions/i });
    await waitFor(() => expect(badge.textContent).toContain("1"));
  });

  it("caps the drawn count at 99+ and keeps the exact number in the name and title", async () => {
    apiFetch.mockImplementation(async () =>
      Array.from({ length: 290 }, (_, i) => ({ ...open[0], id: `d${i}` })),
    );
    renderInbox();
    const badge = await screen.findByRole("button", { name: "Decisions, 290 waiting" });
    expect(badge.getAttribute("title")).toBe("Decisions, 290 waiting");
    expect(badge.querySelector(".app-notify-count")?.textContent).toBe("99+");
  });

  it("leads to the Waiting decisions section instead of opening a panel", async () => {
    const onOpen = vi.fn();
    renderInbox(onOpen);
    fireEvent.click(await screen.findByRole("button", { name: /decisions/i }));
    expect(onOpen).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});
