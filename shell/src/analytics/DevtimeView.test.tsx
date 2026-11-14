import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({ ...(await original<typeof import("../data/client")>()), ...daemon }));

import { daemonFetch, daemonState, devtimeFindings, devtimeOverview, renderWithRouter } from "../test/harness";
import { DevtimeView } from "./DevtimeView";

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
});
