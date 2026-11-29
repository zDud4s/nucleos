import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({ ...(await original<typeof import("../data/client")>()), ...daemon }));

import { daemonFetch, daemonState, devtimeFindings, devtimeOverview, renderWithRouter } from "../test/harness";
import { DevtimeView, groupLeaks, weeklyBars } from "./DevtimeView";

beforeEach(() => {
  daemon.apiFetch.mockReset();
  const report = devtimeOverview();
  report.tokens = { ...report.tokens, by_model: [
    { model: "sonnet", effort: "unknown", input: 10, cache_read: 0, cache_creation: 0, output: 5, messages: 1, cost_usd: null, cost_low: null, cost_high: null },
    { model: "opus", effort: "high", input: 1000, cache_read: 9000, cache_creation: 0, output: 500, messages: 3, cost_usd: 4.2, cost_low: 4.2, cost_high: 4.2 },
  ] };
  const answer = daemonFetch(daemonState({ devtime: report, devtimeFindings: devtimeFindings() }));
  daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => answer(path, init));
});

describe("DevtimeView", () => {
  it("offers the five views by their English names", async () => {
    await renderWithRouter(<DevtimeView days={30} />);
    for (const name of ["Overview", "Top leaks", "Task timeline", "Model scorecard", "Unexplained"]) {
      expect(await screen.findByRole("button", { name })).toBeTruthy();
    }
  });

  it("lists models by name with their n and tokens, never ranked by cost", async () => {
    await renderWithRouter(<DevtimeView days={30} />);
    fireEvent.click(await screen.findByRole("button", { name: "Model scorecard" }));
    const rows = (await screen.findAllByRole("row")).map((row) => row.textContent ?? "");
    expect(rows[1]).toContain("opus");
    expect(rows[1]).toContain("3");
    expect(rows[2]).toContain("sonnet");
    expect(screen.queryByText(/cost/i)).toBeNull();
  });

  it("draws the weekly stacked bar on the overview", async () => {
    await renderWithRouter(<DevtimeView days={30} />);
    expect(await screen.findByRole("img", { name: /stacked weekly bar/i })).toBeTruthy();
  });

  it("draws a gantt with a lane per subagent and saves a rename as an override", async () => {
    const answer = daemon.apiFetch.getMockImplementation()!;
    const span = (lane: string, waste: string | null) => ({ lane, kind: "tool", started_ms: 0, ended_ms: 50, waste, confidence: "exact" });
    const tasks = { precision: { proposed: 0, joined: 0, missed: 0, precision: null, recall: null }, tasks: [{
      session_id: "s1", first_seq: 3, last_seq: 9, started_ms: 0, ended_ms: 100, name: "Refactor", opened: "hard", confidence: "exact", score: 1,
      metrics: { active_ms: 100, useful_ms: 50, rework_ms: 50, avoidable_ms: 0, spans: 2, inferred_share: 0, avoidable_fraction: 0.5, flow_efficiency: 0.5 },
      spans: [span("main", null), span("agent:a1", "rework")],
    }] };
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) =>
      path.includes("/devtime/tasks") ? (init?.method === "PUT" ? { ok: true } : tasks) : answer(path, init));
    await renderWithRouter(<DevtimeView days={30} />);
    fireEvent.click(await screen.findByRole("button", { name: "Task timeline" }));
    expect(await screen.findByRole("img", { name: "Lane agent:a1" })).toBeTruthy();
    fireEvent.change(screen.getByRole("textbox", { name: /name for refactor/i }), { target: { value: "Rewrite" } });
    fireEvent.click(screen.getByRole("button", { name: "Rename" }));
    await vi.waitFor(() => {
      const put = daemon.apiFetch.mock.calls.find(([, init]) => init?.method === "PUT");
      expect(put?.[0]).toBe("/analytics/devtime/tasks/s1/overrides");
      expect(JSON.parse(put?.[1].body)).toEqual({ turn_seq: 3, kind: "rename", name: "Rewrite" });
    });
  });
});

describe("weeklyBars and groupLeaks", () => {
  it("folds days into Monday weeks, oldest first", () => {
    const day = (d: string, useful: number) => ({ day: d, by_waste: { useful, rework: 1, avoidable: 0 } }) as never;
    const bars = weeklyBars([day("2026-11-09", 5), day("2026-11-02", 2), day("2026-11-04", 3)]);
    expect(bars.map((bar) => bar.week)).toEqual(["2026-11-02", "2026-11-09"]);
    expect(bars[0]).toMatchObject({ useful: 5, rework: 2, total: 7 });
  });

  it("counts cases per rule and drops findings marked not rework", () => {
    const finding = (key: string, rule: string, verdict?: string) =>
      ({ finding_key: key, rule_id: rule, feedback: verdict === undefined ? null : { verdict } }) as never;
    const leaks = groupLeaks([finding("a", "r1"), finding("b", "r1"), finding("c", "r2"), finding("d", "r2", "not_rework")]);
    expect(leaks.map((leak) => [leak.first.rule_id, leak.cases])).toEqual([["r1", 2], ["r2", 1]]);
  });
});
