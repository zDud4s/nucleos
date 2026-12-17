import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

const daemon = vi.hoisted(() => ({ apiFetch: vi.fn(), apiText: vi.fn(), probeHealth: vi.fn() }));
vi.mock("../../data/client", async (original) => ({
  ...(await original<typeof import("../../data/client")>()),
  ...daemon,
}));

import { MoreSheet, moreHasAlert } from "./MoreSheet";
import { NAV_ITEMS, PHONE_TABS } from "../nav";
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

describe("moreHasAlert", () => {
  it("is true for a waiting capture or a system alert, and only then", () => {
    expect(moreHasAlert(undefined, false)).toBe(false);
    expect(moreHasAlert({ captures: 0, chats: 4 }, false)).toBe(false);
    expect(moreHasAlert({ captures: 2 }, false)).toBe(true);
    expect(moreHasAlert(undefined, true)).toBe(true);
  });
});

describe("MoreSheet", () => {
  it("lists every destination the tabs do not, and none they do", async () => {
    await renderWithRouter(<MoreSheet open onOpenChange={() => undefined} />);
    const grid = await screen.findByRole("navigation", { name: "More sections" });
    const links = Array.from(grid.querySelectorAll("a")).map((a) => a.getAttribute("href"));
    const expected = NAV_ITEMS.filter((item) => !(PHONE_TABS as readonly string[]).includes(item.id)).map(
      (item) => item.path,
    );
    expect(links).toEqual(expected);
  });

  it("closes when a destination is chosen", async () => {
    const onOpenChange = vi.fn();
    await renderWithRouter(<MoreSheet open onOpenChange={onOpenChange} />);
    const grid = await screen.findByRole("navigation", { name: "More sections" });
    fireEvent.click(grid.querySelector("a") as HTMLElement);
    expect(onOpenChange).toHaveBeenCalledWith(false);
  });

  it("speaks the Brain count", async () => {
    await renderWithRouter(<MoreSheet open onOpenChange={() => undefined} badges={{ captures: 2 }} />);
    expect(await screen.findByRole("link", { name: /^Brain, 2/ })).toBeDefined();
  });

  it("keeps the stop last", async () => {
    await renderWithRouter(<MoreSheet open onOpenChange={() => undefined} />);
    const body = (await screen.findByRole("dialog")).querySelector(".ui-sheet-body") ?? document.body;
    const last = body.lastElementChild;
    expect(last?.className).toBe("more-stop");
  });

  it("draws nothing while closed", async () => {
    await renderWithRouter(<MoreSheet open={false} onOpenChange={() => undefined} />);
    expect(screen.queryByRole("dialog")).toBeNull();
  });
});
