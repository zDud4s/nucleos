import { describe, expect, it, vi } from "vitest";
import { render, screen, waitFor, within } from "@testing-library/react";
import {
  Outlet,
  RouterProvider,
  createMemoryHistory,
  createRootRoute,
  createRoute,
  createRouter,
} from "@tanstack/react-router";
import type { WaitingEvidence, WaitingItem } from "../../data/waiting-items";
import { Detail, type DetailProps } from "./Detail";

function item(over: Partial<WaitingItem> = {}): WaitingItem {
  return {
    id: "dec:1",
    type: "question",
    type_label: "Question",
    category: "decisions",
    queue: "decisions",
    group: { key: "a", label: "Alpha" },
    project: "alpha",
    source: "S2-leaf-3",
    created_at: "2026-12-14T10:00:00Z",
    title: "Title",
    summary: "sum",
    question: "Keep `tests/a.rs` as is?",
    cause: "The gate failed on `tests/a.rs`.",
    evidence: [],
    choices: [{ id: "yes", label: "Keep it", past: "Kept", consequence: "Keeps it", tone: "affirm", is_proposal: true }],
    answerable: false,
    reopenable: false,
    links: [],
    ...over,
  };
}

const EVIDENCE: WaitingEvidence[] = [
  { kind: "list", summary: "Failing", rows: [{ mark: "fail", text: "`a` failed", note: "exit 1", add: "+1", del: "−1" }, { text: "plain" }] },
  { kind: "files", rows: [{ text: "src/a.rs", add: "+3", del: "−1" }] },
  { kind: "commits", rows: [{ text: "Fix it", add: "+1", del: "−0", note: "abc1234" }] },
  { kind: "tradeoffs", cols: [{ name: "Keep", points: [{ sign: "+", text: "Simple" }, { sign: "−", text: "Slow" }] }, { name: "Drop", points: [{ sign: "+", text: "Fast" }] }] },
  { kind: "compare", names: ["A", "B"], tags: ["old", "new"], rows: [{ k: "Size", a: "1", b: "2" }, { k: "Same", a: "x", b: "x" }] },
  { kind: "facts", rows: [{ k: "Branch", v: "`tree/x`" }] },
];

/** A router that knows `/`, `/waiting` and `/runs/$runId`, nothing else. */
function mount(props: DetailProps) {
  const root = createRootRoute({ component: () => <Outlet /> });
  const routes = [
    createRoute({ getParentRoute: () => root, path: "/", component: () => <Detail {...props} /> }),
    createRoute({ getParentRoute: () => root, path: "/waiting", component: () => <p>waiting</p> }),
    createRoute({ getParentRoute: () => root, path: "/runs/$runId", component: () => <p>run</p> }),
  ];
  const router = createRouter({ routeTree: root.addChildren(routes), history: createMemoryHistory({ initialEntries: ["/"] }) });
  return render(<RouterProvider router={router} />);
}

describe("Detail", () => {
  it("renders masthead, question, cause and the impact pill, with the evidence well before the proposal", async () => {
    mount({
      item: item({
        impact: { text: "Blocks `S2-leaf-3`", blocks: true },
        evidence: EVIDENCE,
        proposal: { choice_id: "yes", quote: "it was right" },
      }),
      now: Date.parse("2026-12-14T10:05:00Z"),
    });
    const h2 = await screen.findByRole("heading", { level: 2 });
    expect(h2.textContent).toContain("Keep tests/a.rs as is?");
    expect(document.querySelector(".wp-cause")?.textContent).toContain("The gate failed");
    expect(document.querySelector(".wp-impact")?.textContent).toContain("Blocks S2-leaf-3");
    const well = document.querySelector(".wp-well") as HTMLElement;
    const foot = well.querySelector(".wp-foot") as HTMLElement;
    expect(well.firstElementChild?.classList.contains("wp-ev")).toBe(true);
    expect(foot.textContent).toContain("Proposed: Keep it.");
    expect(foot.textContent).toContain("it was right");
  });

  it("draws no .wp-well when the item has no evidence", async () => {
    mount({ item: item({ evidence: [] }) });
    await screen.findByRole("heading", { level: 2 });
    expect(document.querySelector(".wp-well")).toBeNull();
  });

  it("S6.9: no disclosure inside article.wp-detail for any evidence fixture", async () => {
    for (const ev of [...EVIDENCE.map((e) => [e]), EVIDENCE, []]) {
      const { unmount } = mount({ item: item({ evidence: ev, impact: { text: "x", blocks: false } }) });
      await screen.findByRole("heading", { level: 2 });
      expect(document.querySelectorAll("article.wp-detail").length).toBe(1);
      expect(
        document.querySelectorAll("article.wp-detail details, article.wp-detail [aria-expanded], article.wp-detail .ui-disclosure").length,
      ).toBe(0);
      unmount();
    }
  });

  it("S6.13: a fallback item renders the question and the raw Details facts without console errors", async () => {
    const err = vi.spyOn(console, "error").mockImplementation(() => {});
    const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
    mount({
      item: item({
        type: "other",
        type_label: "Other",
        category: "other",
        question: "What should happen with this?",
        cause: "",
        evidence: [{ kind: "facts", rows: [{ k: "Details", v: "raw daemon text" }] }],
        choices: [],
      }),
    });
    await screen.findByText("What should happen with this?");
    expect(screen.getByText("Details")).toBeTruthy();
    expect(screen.getByText("raw daemon text")).toBeTruthy();
    expect(err).not.toHaveBeenCalled();
    expect(warn).not.toHaveBeenCalled();
    err.mockRestore();
    warn.mockRestore();
  });

  it("ignores an evidence kind it does not know", async () => {
    mount({ item: item({ evidence: [{ kind: "hologram", payload: 1 }, { kind: "facts", rows: [{ k: "K", v: "V" }] }] }) });
    await screen.findByText("V");
    expect(document.querySelectorAll(".wp-ev").length).toBe(1);
  });

  it("shows Diff when the item has a run, with numbers only when the sums are given", async () => {
    const { unmount } = mount({ item: item({ run: { id: 7 } }) });
    const plain = await screen.findByRole("link", { name: "Diff" });
    expect(plain.getAttribute("href")).toBe("/runs/7");
    unmount();
    mount({ item: item({ run: { id: 7 } }), diffSums: { add: 12, del: 3 } });
    expect(await screen.findByRole("link", { name: "Diff +12 −3" })).toBeTruthy();
  });

  it("shows one Diff link when the daemon already sent it", async () => {
    mount({
      item: item({ run: { id: 7 }, links: [{ label: "Diff +4 −1", target: { route: "/runs/7", search: { tab: "diff" } } }] }),
    });
    await screen.findByRole("link", { name: "Diff +4 −1" });
    expect(screen.getAllByRole("link", { name: /Diff/ }).length).toBe(1);
  });

  it("has no Diff link without a run", async () => {
    mount({ item: item() });
    await screen.findByRole("heading", { level: 2 });
    expect(screen.queryByRole("link", { name: /Diff/ })).toBeNull();
  });

  it("hides a link whose route does not exist and keeps one that does", async () => {
    mount({
      item: item({
        links: [
          { label: "Waiting", target: { route: "/waiting" } },
          { label: "Gone", target: { route: "/nowhere" } },
          { label: "Run 4", target: { route: "/runs/4" } },
        ],
      }),
    });
    const nav = await screen.findByRole("navigation", { name: "Related" });
    await waitFor(() => expect(within(nav).getAllByRole("link").length).toBe(2));
    expect(within(nav).queryByText("Gone")).toBeNull();
    expect(within(nav).getByRole("link", { name: "Run 4" }).getAttribute("href")).toBe("/runs/4");
  });

  it("draws no links row when every link is hidden", async () => {
    mount({ item: item({ links: [{ label: "Gone", target: { route: "/nowhere" } }] }) });
    await screen.findByRole("heading", { level: 2 });
    expect(screen.queryByRole("navigation", { name: "Related" })).toBeNull();
  });
});
