import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import { CapacityNumbers } from "./CapacityNumbers";
import { renderWithQuery } from "../test/harness";
import type { CapacityReadout } from "../data/capacity";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

beforeEach(() => {
  daemon.apiFetch.mockReset();
});

function readout(mode: "fixed" | "auto", value: number): CapacityReadout {
  return {
    heavy_dir: null,
    at: 1_765_000_000,
    snapshot: { ts: 1_765_000_000, f: 0.8 },
    fallback: null,
    probed: false,
    numbers: [
      { key: "slots", mode, fixed: 3, H: 8, value, last_change: null, reason: mode === "auto" ? "up: f>0.5" : "" },
    ],
  };
}

describe("CapacityNumbers", () => {
  it("persists the Fixed | Auto choice and shows the effective value the daemon answers", async () => {
    // The daemon's state: the PUT changes the mode, and the refetched readout carries the new value.
    let stored = readout("fixed", 3);
    daemon.apiFetch.mockImplementation(async (path: string, init?: RequestInit) => {
      if (init?.method === "PUT") {
        const { mode } = JSON.parse(String(init.body)) as { mode: "fixed" | "auto" };
        stored = readout(mode, mode === "auto" ? 6 : 3);
        return undefined;
      }
      if (path === "/concurrency/capacity") return stored;
      throw new Error(`unexpected ${path}`);
    });
    renderWithQuery(<CapacityNumbers />);

    const fixed = await screen.findByRole("button", { name: "Fixed" });
    const auto = screen.getByRole("button", { name: "Auto" });
    expect(fixed.getAttribute("aria-pressed")).toBe("true");
    expect(auto.getAttribute("aria-pressed")).toBe("false");
    expect(screen.getByTestId("capacity-value-slots").textContent).toBe("3");

    fireEvent.click(auto);

    await waitFor(() =>
      expect(daemon.apiFetch).toHaveBeenCalledWith("/concurrency/capacity/slots", {
        method: "PUT",
        body: JSON.stringify({ mode: "auto" }),
      }),
    );
    await waitFor(() => expect(screen.getByTestId("capacity-value-slots").textContent).toBe("6"));
    expect(screen.getByRole("button", { name: "Auto" }).getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByRole("button", { name: "Fixed" }).getAttribute("aria-pressed")).toBe("false");
  });

  it("does not write when the chosen mode is already stored", async () => {
    daemon.apiFetch.mockResolvedValue(readout("auto", 5));
    renderWithQuery(<CapacityNumbers />);

    fireEvent.click(await screen.findByRole("button", { name: "Auto" }));

    expect(daemon.apiFetch).not.toHaveBeenCalledWith(expect.anything(), expect.objectContaining({ method: "PUT" }));
    expect(screen.getByTestId("capacity-value-slots").textContent).toBe("5");
  });

  it("keeps the ceiling and the reason off the line", async () => {
    daemon.apiFetch.mockResolvedValue(readout("auto", 6));
    renderWithQuery(<CapacityNumbers />);

    await screen.findByRole("button", { name: "Auto" });
    expect(screen.queryByText("up: f>0.5")).toBeNull();
    expect(screen.getByRole("button", { name: "About slots per project" })).toBeTruthy();
  });
});
