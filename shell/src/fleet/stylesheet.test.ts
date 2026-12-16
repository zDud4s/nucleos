// @vitest-environment node
import { readFileSync } from "node:fs";
import { describe, expect, it } from "vitest";

const css = readFileSync(new URL("../pages/fleet.css", import.meta.url), "utf8").replace(/\/\*[\s\S]*?\*\//g, "");
const rules = [...css.matchAll(/([^{}@]+)\{([^{}]*)\}/g)].map(([, selector]) => ({
  selectors: selector.split(",").map((s) => s.trim()),
}));

describe("fleet.css", () => {
  it("defines the classes the terminal, the top bar and the page draw by name", () => {
    for (const selector of [".fleet-st", ".fleet-conn", ".fleet-term-card"]) {
      const defined = rules.some((r) => r.selectors.some((s) => s.split(/\s+/).includes(selector)));
      expect(defined, selector).toBe(true);
    }
  });
});
