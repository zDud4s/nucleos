import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, screen, waitFor } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../../data/client", async (original) => ({
  ...(await original<typeof import("../../data/client")>()),
  ...daemon,
}));

import { TabBar } from "./TabBar";
import { daemonFetch, daemonState, renderWithRouter } from "../../test/harness";

beforeEach(() => {
  daemon.apiFetch.mockReset();
  daemon.apiText.mockReset();
  daemon.probeHealth.mockReset();
  daemon.probeHealth.mockResolvedValue(true);
  daemon.apiText.mockResolvedValue("daemon running");
  daemon.apiFetch.mockImplementation(daemonFetch(daemonState()));
  localStorage.clear();
});

describe("TabBar", () => {
  it("draws the four tabs and More, in order", async () => {
    await renderWithRouter(<TabBar />);
    const bar = screen.getByRole("navigation", { name: "Sections" });
    const labels = Array.from(bar.querySelectorAll(".tab-label")).map((el) => el.textContent);
    expect(labels).toEqual(["Home", "Waiting", "Chats", "Runs", "Mais"]);
  });

  it("marks the tab of the current route", async () => {
    await renderWithRouter(<TabBar />, { initialPath: "/runs" });
    const bar = screen.getByRole("navigation", { name: "Sections" });
    const current = bar.querySelector("[aria-current='page']");
    expect(current?.textContent).toContain("Runs");
  });

  it("speaks a count as part of the tab's name", async () => {
    await renderWithRouter(<TabBar badges={{ proposals: 3 }} />);
    expect(screen.getByRole("link", { name: /^Waiting, 3/ })).toBeDefined();
  });

  it("puts a dot on More when something outside the tabs wants attention", async () => {
    await renderWithRouter(<TabBar systemAlert />);
    expect(screen.getByRole("button", { name: "Mais, needs attention" })).toBeDefined();
  });

  it("opens the sheet from More", async () => {
    await renderWithRouter(<TabBar />);
    expect(screen.queryByRole("dialog")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Mais" }));
    expect(await screen.findByRole("dialog")).toBeDefined();
  });

  it("steps aside while a text field has focus", async () => {
    const { container } = await renderWithRouter(
      <>
        <TabBar />
        <input aria-label="Field" />
      </>,
    );
    const bar = container.ownerDocument.querySelector(".tabbar");
    expect(bar?.getAttribute("data-hidden")).toBeNull();

    act(() => screen.getByLabelText("Field").focus());
    await waitFor(() => expect(bar?.getAttribute("data-hidden")).toBe("true"));

    act(() => screen.getByLabelText("Field").blur());
    await waitFor(() => expect(bar?.getAttribute("data-hidden")).toBeNull());
  });
});
