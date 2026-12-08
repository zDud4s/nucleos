import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { applyTheme, readTheme, resolveTheme, startTheme, writeTheme } from "./theme";

/** A controllable `prefers-color-scheme: light` query. */
function mockScheme(light: boolean) {
  const listeners = new Set<() => void>();
  const query = {
    matches: light,
    addEventListener: (_: string, fn: () => void) => listeners.add(fn),
    removeEventListener: (_: string, fn: () => void) => listeners.delete(fn),
  };
  window.matchMedia = vi.fn().mockReturnValue(query) as unknown as typeof window.matchMedia;
  return {
    flip(next: boolean) {
      query.matches = next;
      listeners.forEach((fn) => fn());
    },
  };
}

const root = () => document.documentElement.dataset.theme;

beforeEach(() => window.localStorage.removeItem("nucleos.theme"));
afterEach(() => delete document.documentElement.dataset.theme);

describe("theme", () => {
  it("defaults to system, and treats an invalid value as system", () => {
    expect(readTheme()).toBe("system");
    window.localStorage.setItem("nucleos.theme", "purple");
    expect(readTheme()).toBe("system");
  });

  it("persists the choice and applies the resolved value", () => {
    mockScheme(true);
    writeTheme("dark");
    expect(readTheme()).toBe("dark");
    expect(root()).toBe("dark");
    writeTheme("light");
    expect(window.localStorage.getItem("nucleos.theme")).toBe("light");
    expect(root()).toBe("light");
  });

  it("resolves system through the OS preference", () => {
    mockScheme(true);
    expect(resolveTheme("system")).toBe("light");
    mockScheme(false);
    expect(resolveTheme("system")).toBe("dark");
  });

  it("follows the OS while on system, and ignores it when forced", () => {
    const scheme = mockScheme(false);
    startTheme();
    expect(root()).toBe("dark");
    scheme.flip(true);
    expect(root()).toBe("light");

    writeTheme("dark");
    scheme.flip(false);
    scheme.flip(true);
    expect(root()).toBe("dark");
  });

  it("applies without matchMedia (falls back to dark)", () => {
    // @ts-expect-error simulating an environment without matchMedia
    window.matchMedia = undefined;
    applyTheme();
    expect(root()).toBe("dark");
  });
});
