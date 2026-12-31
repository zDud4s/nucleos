import { beforeEach, describe, expect, it } from "vitest";
import type { WaitingItem } from "../../data/waiting-items";
import {
  countFor,
  asFilter,
  scopeForQueue,
  groupItems,
  groupMatchesProject,
  readCollapsed,
  writeCollapsed,
} from "./grouping";

function item(id: string, over: Partial<WaitingItem> = {}): WaitingItem {
  return {
    id,
    type: "question",
    type_label: "Question",
    category: "decisions",
    queue: "decisions",
    group: { key: "a", label: "Alpha" },
    project: "a",
    source: "s",
    created_at: "2026-12-14T10:00:00Z",
    title: id,
    summary: "",
    question: "",
    cause: "",
    evidence: [],
    choices: [],
    answerable: false,
    reopenable: false,
    links: [],
    ...over,
  };
}

describe("scopeForQueue (§S2.2)", () => {
  it("scopes each queue key to its own kind; other is a filter", () => {
    expect(scopeForQueue(undefined)).toEqual({ filter: "all" });
    expect(scopeForQueue("other")).toEqual({ filter: "other" });
    for (const q of ["decisions", "approvals", "teamActions", "recruits", "git", "wheel", "merges", "exclusions"]) {
      expect(scopeForQueue(q)).toEqual({ kind: q, filter: "all" });
    }
  });
  it("rejects an unknown key, and inherited property names", () => {
    expect(scopeForQueue("nope")).toBeUndefined();
    expect(scopeForQueue("toString")).toBeUndefined();
    expect(asFilter("approvals")).toBe("approvals");
    expect(asFilter("auto")).toBeUndefined();
  });
});

describe("groupItems", () => {
  it("orders groups by their oldest item and puts No project last", () => {
    const groups = groupItems(
      [
        item("1", { group: null, created_at: "2026-12-14T08:00:00Z" }),
        item("2", { group: { key: "b", label: "Beta" }, created_at: "2026-12-14T09:00:00Z" }),
        item("3", { group: { key: "a", label: "Alpha" }, created_at: "2026-12-14T07:00:00Z" }),
        item("4", { group: { key: "b", label: "Beta" }, created_at: "2026-12-14T06:00:00Z" }),
      ],
      "all",
    );
    expect(groups.map((g) => g.label)).toEqual(["Beta", "Alpha", "No project"]);
    expect(groups[0].rows.map((r) => r.id)).toEqual(["4", "2"]);
  });
  it("filters by category and counts it", () => {
    const items = [item("1"), item("2", { category: "approvals" })];
    expect(groupItems(items, "approvals").flatMap((g) => g.rows.map((r) => r.id))).toEqual(["2"]);
    expect(countFor(items, "all")).toBe(2);
    expect(countFor(items, "other")).toBe(0);
  });
});

describe("project match and collapse storage", () => {
  beforeEach(() => window.localStorage.clear());
  it("matches the key or the label", () => {
    expect(groupMatchesProject({ key: "a", label: "Alpha" }, "a")).toBe(true);
    expect(groupMatchesProject({ key: "a", label: "Alpha" }, "Alpha")).toBe(true);
    expect(groupMatchesProject({ key: "a", label: "Alpha" }, "b")).toBe(false);
  });
  it("remembers a fold and forgets it on expand", () => {
    writeCollapsed("a", true);
    expect(readCollapsed("a")).toBe(true);
    writeCollapsed("a", false);
    expect(readCollapsed("a")).toBe(false);
  });
});
