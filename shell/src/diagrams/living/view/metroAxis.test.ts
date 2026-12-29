import { expect, it } from "vitest";
import type { Lane } from "./metro";
import { timeAxis } from "./metroAxis";

const HOUR = 3600;
const lane = (partial: boolean): Lane => ({
  key: "t:a", name: "a", t0: 0, t1: 24 * HOUR, periods: [[0, HOUR, "T"], [20 * HOUR, 24 * HOUR, "T"]], stations: [], state: "", partial,
});
const trunk: Lane = { key: "p:p", name: "p", t0: 0, t1: 24 * HOUR, periods: [], stations: [], state: "", trunk: true };
const parts = (partial: boolean) => timeAxis({ trunk, lanes: [lane(partial)], now: 24 * HOUR }, 0, 1000).parts.length;

it("cuts a long silence once every line is in, and never while one is still being read", () => {
  expect(parts(false)).toBe(2);
  expect(parts(true)).toBe(1);
});
