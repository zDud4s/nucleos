import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, screen, waitFor } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));
const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../data/client", async (original) => ({
  ...(await original<typeof import("../data/client")>()),
  ...daemon,
}));

import { NodeActions } from "./NodeActions";
import { node } from "./test-fixtures";
import { renderWithRouter } from "../test/harness";

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiText.mockReset();
  daemon.apiFetch.mockResolvedValue(undefined);
  daemon.apiText.mockResolvedValue("");
});

const ALL = { stop: true, open_run: true, full_transcript: true, pin: true };

const job = (over: { pinned?: boolean } = {}) => node("cc:root", { label: "job", capabilities: ALL, run_id: 7, ...over });

const stopButton = () => screen.getByRole("button", { name: "Stop job" }) as HTMLButtonElement;

describe("NodeActions", () => {
  it("links to the run", async () => {
    await renderWithRouter(<NodeActions node={job()} />);
    expect(screen.getByRole("link", { name: "Open the run" }).getAttribute("href")).toContain("/runs/7");
  });

  it("asks before stopping, and Yes cancels the run through the RunDetail hook", async () => {
    await renderWithRouter(<NodeActions node={job()} />);
    fireEvent.click(stopButton());
    expect(screen.getByText("Stop this run?")).toBeDefined();
    expect(daemon.apiText).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "No" }));
    expect(screen.queryByText("Stop this run?")).toBeNull();

    fireEvent.click(stopButton());
    fireEvent.click(screen.getByRole("button", { name: "Yes" }));
    await waitFor(() => expect(daemon.apiText).toHaveBeenCalledWith("/runs/7/cancel", { method: "POST" }));
  });

  it("cannot arm a second stop while the first is in flight", async () => {
    let finish!: () => void;
    daemon.apiText.mockReturnValue(new Promise<string>((resolve) => void (finish = () => resolve(""))));
    await renderWithRouter(<NodeActions node={job()} />);
    fireEvent.click(stopButton());
    fireEvent.click(screen.getByRole("button", { name: "Yes" }));
    await waitFor(() => expect(stopButton().disabled).toBe(true));
    fireEvent.click(stopButton());
    expect(screen.queryByText("Stop this run?")).toBeNull();
    await act(async () => finish());
    await waitFor(() => expect(stopButton().disabled).toBe(false));
  });

  it("Escape disarms the stop confirmation", async () => {
    await renderWithRouter(<NodeActions node={job()} />);
    fireEvent.click(stopButton());
    fireEvent.keyDown(screen.getByRole("group", { name: "Confirm stop" }), { key: "Escape" });
    expect(screen.queryByText("Stop this run?")).toBeNull();
    expect(daemon.apiText).not.toHaveBeenCalled();
  });

  it("unpins a pinned tree through the pin route", async () => {
    await renderWithRouter(<NodeActions node={job({ pinned: true })} />);
    fireEvent.click(screen.getByRole("button", { name: "Pin this tree" }));
    await waitFor(() => expect(daemon.apiFetch).toHaveBeenCalledWith("/fleet/pins/cc%3Aroot", { method: "DELETE" }));
  });

  it("says so, briefly, when a pin does not go through", async () => {
    daemon.apiFetch.mockRejectedValueOnce(new Error("refused"));
    await renderWithRouter(<NodeActions node={job()} />);
    fireEvent.click(screen.getByRole("button", { name: "Pin this tree" }));
    expect(await screen.findByText("could not pin")).toBeDefined();
  });
});
