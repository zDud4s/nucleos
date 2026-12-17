// @vitest-environment node
import { describe, expect, it } from "vitest";

import { isKnownEvidence } from "../data/waiting-items";
import { answer } from "./daemon";
import {
  PREVIEW_WAITING_HANDLED,
  PREVIEW_WAITING_ITEMS,
  PREVIEW_WAITING_ITEMS_ENVELOPE,
  previewWaitingHandled,
} from "./waiting-items-fixture";

describe("the waiting-items preview fixture", () => {
  it("carries namespaced ids, at most two choices, and evidence the shell knows", () => {
    expect(PREVIEW_WAITING_ITEMS.length).toBeGreaterThan(0);
    const ids = PREVIEW_WAITING_ITEMS.map((i) => i.id);
    expect(new Set(ids).size).toBe(ids.length);
    for (const item of PREVIEW_WAITING_ITEMS) {
      expect(item.id).toMatch(/^(dec|prop|team|vcs|merge|excl|wheel):/);
      expect(item.choices.length).toBeLessThanOrEqual(2);
      for (const e of item.evidence) expect(isKnownEvidence(e)).toBe(true);
    }
  });

  it("covers each source namespace", () => {
    const prefixes = new Set(PREVIEW_WAITING_ITEMS.map((i) => i.id.split(":")[0]));
    expect([...prefixes].sort()).toEqual(["dec", "excl", "merge", "prop", "team", "vcs", "wheel"]);
  });

  it("marks only dec: rows as reopenable in the handled list", () => {
    for (const h of PREVIEW_WAITING_HANDLED) expect(h.reopenable).toBe(h.id.startsWith("dec:"));
  });
});

describe("previewWaitingHandled", () => {
  it("keeps what was answered at or after `since`", () => {
    expect(previewWaitingHandled("2026-12-14T00:00:00Z").items).toHaveLength(PREVIEW_WAITING_HANDLED.length);
    const ids = previewWaitingHandled("2026-12-14T08:00:00Z").items.map((h) => h.id);
    expect(ids).toEqual(["dec:d-0f31", "prop:311"]);
    expect(previewWaitingHandled("2026-12-15T00:00:00Z").items).toEqual([]);
  });

  it("returns everything when `since` is absent or unreadable", () => {
    expect(previewWaitingHandled(null).items).toHaveLength(PREVIEW_WAITING_HANDLED.length);
    expect(previewWaitingHandled("garbage").items).toHaveLength(PREVIEW_WAITING_HANDLED.length);
  });
});

describe("the preview daemon", () => {
  it("answers GET /waiting/items with the envelope", () => {
    expect(answer("/waiting/items")).toEqual(PREVIEW_WAITING_ITEMS_ENVELOPE);
  });

  it("answers GET /waiting/handled with `since` applied", () => {
    expect(answer("/waiting/handled?since=2026-12-15T00:00:00Z")).toEqual({ v: 1, items: [] });
    expect(answer("/waiting/handled")).toEqual(previewWaitingHandled(null));
  });

  it("accepts the three writes and returns nothing", () => {
    for (const verb of ["choose", "answer", "reopen"]) {
      expect(answer(`/waiting/items/dec%3Ad-1/${verb}`, { method: "POST" })).toBeUndefined();
    }
  });
});
