import { describe, expect, it } from "vitest";
import { fitScale } from "./engine";
import { TONECOL } from "./types";

describe("fitScale", () => {
  it("never shrinks a scene, so 11px graph text stays 11px on screen", () => {
    expect(fitScale(170, 560, 1400, 700)).toBe(1);
    expect(fitScale(586, 400, 1100, 900)).toBe(1);
  });

  it("still enlarges a small scene, up to its ceiling", () => {
    expect(fitScale(1100, 660, 1000, 600)).toBeCloseTo(1.1);
    expect(fitScale(2000, 2000, 400, 400)).toBe(1.2);
  });
});

describe("TONECOL", () => {
  it("takes every tone from a theme token", () => {
    for (const colour of Object.values(TONECOL)) expect(colour).toMatch(/^var\(--[a-z-]+\)$/);
  });
});
