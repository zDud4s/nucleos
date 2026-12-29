import { describe, expect, it } from "vitest";
import { status } from "./status";

const at = (checks: number, agents: number, trees: number, error: string | null = null) =>
  new Map([
    ["checks", { good: checks, error }],
    ["agents", { good: agents, error: null }],
    ["trees", { good: trees, error: null }],
  ]);

describe("freshness", () => {
  it("is as old as the oldest source, the journal being allowed its cadence", () => {
    expect(status(at(998, 996, 940), true, 1000).age).toBe(4);
    expect(status(at(998, 996, 800), true, 1000).age).toBe(110);
  });

  it("has no age without a picture or without a source ever read", () => {
    expect(status(at(998, 996, 940), false, 1000).age).toBeNull();
    expect(status(new Map(), true, 1000).age).toBeNull();
  });

  it("says down only when the checks say so", () => {
    expect(status(at(900, 996, 940, "down"), true, 1000)).toMatchObject({ down: true, age: 100 });
    expect(status(at(998, 996, 940, "HTTP 500"), true, 1000).down).toBe(false);
  });
});
