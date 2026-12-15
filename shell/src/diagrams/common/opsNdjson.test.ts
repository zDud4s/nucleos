// @vitest-environment node
import { describe, expect, it } from "vitest";
import { parseOpsEvent, parseSnapshot } from "./opsNdjson";

const row = {
  seq: 7,
  entity_kind: "task",
  id: "t1",
  from: "queued",
  to: "running",
  cause: "claim",
  run_id: "r1",
  at: "2026-12-14T10:00:00Z",
};

describe("parseSnapshot", () => {
  it("reads stages with count, oldest age and items", () => {
    const snap = parseSnapshot({
      seq: 5,
      stages: [{ stage: "queued", count: 2, oldest_age_s: 90, items: [{ id: "a", kind: "task", state: "queued", age_s: 90, label: "A" }, { nope: 1 }] }],
      skeleton: "abc",
      skeleton_stale: true,
    });
    expect(snap).toEqual({
      seq: 5,
      stages: [{ stage: "queued", count: 2, oldest_age_s: 90, items: [{ id: "a", kind: "task", state: "queued", age_s: 90, label: "A" }] }],
      skeleton: "abc",
      skeleton_stale: true,
    });
  });

  it("falls back to the item count and tolerates a missing seq", () => {
    const snap = parseSnapshot({ stages: [{ stage: "s", items: [{ id: "a" }, { id: "b" }] }, { bad: true }] });
    expect(snap?.seq).toBe(0);
    expect(snap?.stages).toHaveLength(1);
    expect(snap?.stages[0].count).toBe(2);
  });

  it("is null without stages", () => {
    expect(parseSnapshot(null)).toBeNull();
    expect(parseSnapshot({ seq: 1 })).toBeNull();
    expect(parseSnapshot([])).toBeNull();
  });
});

describe("parseOpsEvent", () => {
  it("reads a flat or a nested snapshot", () => {
    const flat = parseOpsEvent(JSON.stringify({ t: "snapshot", seq: 3, stages: [] }));
    const nested = parseOpsEvent(JSON.stringify({ t: "snapshot", snapshot: { seq: 3, stages: [] } }));
    expect(flat).toEqual({ t: "snapshot", snapshot: { seq: 3, stages: [], skeleton: undefined, skeleton_stale: undefined } });
    expect(nested).toEqual(flat);
  });

  it("reads a flat or a nested transition", () => {
    const expected = { t: "transition", transition: row };
    expect(parseOpsEvent(JSON.stringify({ t: "transition", ...row }))).toEqual(expected);
    expect(parseOpsEvent(JSON.stringify({ t: "transition", transition: row }))).toEqual(expected);
  });

  it("keeps null for a missing from/cause/run_id", () => {
    const ev = parseOpsEvent(JSON.stringify({ t: "transition", seq: 1, entity_kind: "k", id: "i", to: "x", at: "z" }));
    expect(ev).toEqual({ t: "transition", transition: { seq: 1, entity_kind: "k", id: "i", from: null, to: "x", cause: null, run_id: null, at: "z" } });
  });

  it("reads heartbeat and resync", () => {
    expect(parseOpsEvent('{"t":"heartbeat"}')).toEqual({ t: "heartbeat" });
    expect(parseOpsEvent('{"t":"resync","seq":9}')).toEqual({ t: "resync", seq: 9 });
    expect(parseOpsEvent('{"t":"resync"}')).toEqual({ t: "resync", seq: 0 });
  });

  it("drops what it does not understand", () => {
    for (const line of ["", "nope", "[]", "{}", '{"t":"wat"}', '{"t":"transition","seq":"x"}', '{"t":"snapshot"}']) {
      expect(parseOpsEvent(line), line).toBeNull();
    }
  });
});
