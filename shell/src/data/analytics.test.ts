// @vitest-environment node
import { describe, expect, it } from "vitest";
import { DEFAULT_DAYS, WINDOWS, analyticsPath, parseDays, quotaPath, validateAnalyticsSearch } from "./analytics";
import { keys } from "./keys";

describe("parseDays", () => {
  it("accepts exactly the three windows the núcleo serves, as numbers or as search strings", () => {
    expect(WINDOWS).toEqual([7, 30, 90]);
    expect(parseDays(7)).toBe(7);
    expect(parseDays("30")).toBe(30);
    expect(parseDays("90")).toBe(90);
  });

  it("refuses anything else rather than clamping it, as the route does (spec §4.1)", () => {
    for (const raw of [14, "14", "abc", "", undefined, null, 30.5, "7d"]) {
      expect(parseDays(raw), String(raw)).toBeUndefined();
    }
    expect(DEFAULT_DAYS).toBe(30);
  });
});

describe("analytics paths and keys", () => {
  it("asks the global route, or the project's, always with the window", () => {
    expect(analyticsPath(undefined, 30)).toBe("/analytics?days=30");
    expect(analyticsPath("a b", 7)).toBe("/projects/a%20b/analytics?days=7");
    expect(quotaPath(90)).toBe("/analytics/quota?days=90");
  });

  it("keys the project's analytics under the project, so removing it evicts them", () => {
    expect(keys.projects.analytics("nucleos", 30)).toEqual(["projects", "nucleos", "analytics", 30]);
    expect(keys.analytics.global(7)).toEqual(["analytics", "global", 7]);
    expect(keys.analytics.quota(7)).toEqual(["analytics", "quota", 7]);
  });
});

describe("the machine filter", () => {
  it("the_machine_is_part_of_the_query_key_and_the_path", () => {
    expect(analyticsPath(undefined, 30, "m1")).toBe("/analytics?days=30&machine=m1");
    expect(quotaPath(7, "m 1")).toBe("/analytics/quota?days=7&machine=m%201");
    expect(keys.analytics.global(30, "m1")).toEqual(["analytics", "global", 30, "m1"]);
    expect(keys.analytics.global(30)).toEqual(["analytics", "global", 30]);
    expect(validateAnalyticsSearch({ machine: "m1" })).toEqual({ machine: "m1" });
    expect(validateAnalyticsSearch({ machine: "" })).toEqual({});
  });
});

describe("validateAnalyticsSearch", () => {
  it("keeps a window the route serves and drops anything else, so the page falls back to 30", () => {
    expect(validateAnalyticsSearch({ days: "7" })).toEqual({ days: 7 });
    expect(validateAnalyticsSearch({ days: 90 })).toEqual({ days: 90 });
    expect(validateAnalyticsSearch({ days: "14" })).toEqual({});
    expect(validateAnalyticsSearch({})).toEqual({});
  });

  it("keeps a section the page knows and drops anything else", () => {
    expect(validateAnalyticsSearch({ section: "pipeline" })).toEqual({ section: "pipeline" });
    expect(validateAnalyticsSearch({ section: "summary" })).toEqual({ section: "summary" });
    expect(validateAnalyticsSearch({ section: "devtime" })).toEqual({ section: "devtime" });
    expect(validateAnalyticsSearch({ section: "bogus" })).toEqual({});
    expect(validateAnalyticsSearch({ section: 3 })).toEqual({});
  });

  it("validates the section and the window independently", () => {
    expect(validateAnalyticsSearch({ days: "7", section: "devtime" })).toEqual({ days: 7, section: "devtime" });
    expect(validateAnalyticsSearch({ days: "14", section: "pipeline" })).toEqual({ section: "pipeline" });
  });
});
