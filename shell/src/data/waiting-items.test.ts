// @vitest-environment node
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import {
  isKnownEvidence,
  WAITING_ITEMS_VERSION,
  type WaitingEvidence,
  type WaitingItemsEnvelope,
} from "./waiting-items";

// Single fixture shared with the Rust contract test.
const FIXTURE = fileURLToPath(
  new URL("../../../core/src/waiting/fixtures/items.json", import.meta.url),
);
const env = JSON.parse(readFileSync(FIXTURE, "utf8")) as WaitingItemsEnvelope;

function strings(v: unknown, out: string[] = []): string[] {
  if (typeof v === "string") out.push(v);
  else if (Array.isArray(v)) v.forEach((x) => strings(x, out));
  else if (v && typeof v === "object") Object.values(v).forEach((x) => strings(x, out));
  return out;
}

describe("waiting items fixture", () => {
  it("has the v1 envelope and the nine prototype items", () => {
    expect(env.v).toBe(WAITING_ITEMS_VERSION);
    expect(env.items).toHaveLength(9);
  });

  it("has unique ids", () => {
    const ids = env.items.map((i) => i.id);
    expect(new Set(ids).size).toBe(ids.length);
  });

  it("satisfies the contract invariants", () => {
    for (const it of env.items) {
      expect(it.choices.length, it.id).toBeLessThanOrEqual(2);
      const ids = it.choices.map((c) => c.id);
      expect(new Set(ids).size, it.id).toBe(ids.length);
      if (it.proposal) expect(ids, it.id).toContain(it.proposal.choice_id);
      if (it.answerable) {
        expect((it.answer_consequence ?? "").trim(), it.id).not.toBe("");
      }
      for (const l of it.links) expect(l.target.route.startsWith("/"), it.id).toBe(true);
      expect(Number.isNaN(Date.parse(it.created_at)), it.id).toBe(false);
      expect(it.created_at, it.id).toMatch(/^\d{4}-\d{2}-\d{2}T.*(Z|[+-]\d{2}:\d{2})$/);
    }
  });

  it("has no HTML in text fields", () => {
    for (const s of strings(env)) expect(/[<>]/.test(s), s).toBe(false);
  });

  it("only uses known evidence kinds", () => {
    for (const it of env.items) {
      for (const e of it.evidence) expect(isKnownEvidence(e), `${it.id}:${e.kind}`).toBe(true);
    }
  });

  it("tolerates an unknown evidence kind", () => {
    const e: WaitingEvidence = { kind: "timeline", steps: [1, 2] };
    expect(isKnownEvidence(e)).toBe(false);
  });
});
