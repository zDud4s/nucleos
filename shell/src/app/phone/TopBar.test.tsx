import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, screen } from "@testing-library/react";

vi.mock("@tauri-apps/api/core", () => ({ invoke: vi.fn() }));

import { TopBar, detailFor } from "./TopBar";
import { renderWithRouter } from "../../test/harness";

beforeEach(() => {
  localStorage.clear();
});

describe("detailFor", () => {
  it("finds a detail route and fills its parent", () => {
    expect(detailFor("/runs/42")).toEqual({ parent: "/runs", tab: false });
    expect(detailFor("/agents/scout")).toEqual({ parent: "/agents", tab: false });
  });

  it("prefers the literal route over a parameter one", () => {
    expect(detailFor("/projects/new")).toEqual({ parent: "/projects", tab: false });
  });

  it("knows nothing of a top-level destination", () => {
    expect(detailFor("/runs")).toBeUndefined();
    expect(detailFor("/nowhere/at/all/here")).toBeUndefined();
  });
});

describe("TopBar", () => {
  it("titles the page by its nav label and offers no Back on a top-level page", async () => {
    await renderWithRouter(<TopBar projects={[]} />, { initialPath: "/runs" });
    expect(screen.getByRole("banner").querySelector(".topbar-title")?.textContent).toBe("Runs");
    expect(screen.queryByRole("button", { name: "Voltar" })).toBeNull();
  });

  it("opens the palette from Search", async () => {
    await renderWithRouter(<TopBar projects={[]} />);
    fireEvent.click(screen.getByRole("button", { name: "Search" }));
    expect(await screen.findByRole("dialog", { name: /go to anything/i })).toBeDefined();
  });
});
