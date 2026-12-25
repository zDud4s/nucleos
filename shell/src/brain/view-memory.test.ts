import { afterEach, describe, expect, it, vi } from "vitest";
import { rememberedView, rememberView } from "./view-memory";

function pointer(coarse: boolean) {
  vi.stubGlobal("matchMedia", (query: string) => ({
    matches: coarse && query === "(pointer: coarse)",
    media: query,
    addEventListener: () => {},
    removeEventListener: () => {},
  }));
}

describe("rememberedView", () => {
  afterEach(() => {
    vi.unstubAllGlobals();
    window.localStorage.clear();
  });

  it("restores the graph with a fine pointer", () => {
    pointer(false);
    rememberView("graph");
    expect(rememberedView()).toBe("graph");
  });

  it("does not reopen on the graph with a coarse pointer", () => {
    pointer(true);
    rememberView("graph");
    expect(rememberedView()).toBeNull();
  });

  it("still restores the other views with a coarse pointer", () => {
    pointer(true);
    rememberView("list");
    expect(rememberedView()).toBe("list");
  });
});
