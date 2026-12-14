// @vitest-environment node
import { describe, expect, it, vi } from "vitest";
import { COMET_FRESH_MS, createOpsStore } from "./opsStore";
import type { OpsSnapshot, OpsTransition } from "./opsTypes";

const NOW = Date.parse("2026-12-14T10:00:00Z");
const snap = (seq: number): OpsSnapshot => ({ seq, stages: [] });
const tr = (seq: number, ageMs = 0): OpsTransition => ({
  seq,
  entity_kind: "task",
  id: `t${seq}`,
  from: "queued",
  to: "running",
  cause: null,
  run_id: null,
  at: new Date(NOW - ageMs).toISOString(),
});

function setup() {
  const store = createOpsStore(() => NOW);
  const fired: OpsTransition[] = [];
  store.onTransition((r) => fired.push(r));
  return { store, fired };
}

describe("ops store", () => {
  it("a snapshot is state, never news: it fires no comet", () => {
    const { store, fired } = setup();
    store.apply({ t: "snapshot", snapshot: snap(10) });
    store.apply({ t: "snapshot", snapshot: snap(11) });
    expect(fired).toEqual([]);
    expect(store.getState().seq).toBe(11);
  });

  it("fires once per real live transition", () => {
    const { store, fired } = setup();
    store.apply({ t: "snapshot", snapshot: snap(1) });
    store.apply({ t: "transition", transition: tr(2) });
    store.apply({ t: "transition", transition: tr(3) });
    expect(fired.map((r) => r.seq)).toEqual([2, 3]);
    expect(store.getState().recent.map((r) => r.seq)).toEqual([2, 3]);
  });

  it("ignores a duplicate or an older seq", () => {
    const { store, fired } = setup();
    store.apply({ t: "snapshot", snapshot: snap(5) });
    store.apply({ t: "transition", transition: tr(6) });
    store.apply({ t: "transition", transition: tr(6) });
    store.apply({ t: "transition", transition: tr(5) });
    store.apply({ t: "transition", transition: tr(2) });
    expect(fired.map((r) => r.seq)).toEqual([6]);
  });

  it("ignores transitions that arrive before a snapshot", () => {
    const { store, fired } = setup();
    store.apply({ t: "transition", transition: tr(1) });
    expect(fired).toEqual([]);
    expect(store.getState().recent).toEqual([]);
  });

  it("a stale `at` is catch-up, not news: recorded but silent", () => {
    const { store, fired } = setup();
    store.apply({ t: "snapshot", snapshot: snap(1) });
    store.apply({ t: "transition", transition: tr(2, COMET_FRESH_MS + 1) });
    store.apply({ t: "transition", transition: { ...tr(3), at: "garbage" } });
    expect(fired).toEqual([]);
    expect(store.getState().seq).toBe(3);
    store.apply({ t: "transition", transition: tr(4, COMET_FRESH_MS) });
    expect(fired.map((r) => r.seq)).toEqual([4]);
  });

  it("after a reconnect snapshot the old seq no longer blocks new rows, and nothing replays", () => {
    const { store, fired } = setup();
    store.apply({ t: "snapshot", snapshot: snap(50) });
    store.apply({ t: "transition", transition: tr(51) });
    store.apply({ t: "snapshot", snapshot: snap(10) });
    expect(store.getState().recent).toEqual([]);
    store.apply({ t: "transition", transition: tr(11) });
    expect(fired.map((r) => r.seq)).toEqual([51, 11]);
  });

  it("resync forgets the place and asks for a reconnect", () => {
    const { store } = setup();
    store.apply({ t: "snapshot", snapshot: snap(5) });
    expect(store.apply({ t: "resync", seq: 5 })).toBe("resync");
    expect(store.getState()).toMatchObject({ snapshot: null, seq: -1, recent: [] });
  });

  it("a heartbeat changes nothing", () => {
    const { store } = setup();
    const listener = vi.fn();
    store.subscribe(listener);
    store.apply({ t: "heartbeat" });
    expect(listener).not.toHaveBeenCalled();
  });

  it("notifies subscribers and stops after unsubscribe", () => {
    const { store } = setup();
    const listener = vi.fn();
    const off = store.subscribe(listener);
    store.apply({ t: "snapshot", snapshot: snap(1) });
    expect(listener).toHaveBeenCalledTimes(1);
    off();
    store.setConnection("live");
    expect(listener).toHaveBeenCalledTimes(1);
  });

  it("setSnapshot replaces the body without touching the live seq, and fires nothing", () => {
    const { store, fired } = setup();
    store.apply({ t: "snapshot", snapshot: snap(5) });
    store.setSnapshot(snap(99));
    expect(store.getState().snapshot?.seq).toBe(99);
    expect(store.getState().seq).toBe(5);
    expect(fired).toEqual([]);
  });

  it("caps the recent list", () => {
    const { store } = setup();
    store.apply({ t: "snapshot", snapshot: snap(0) });
    for (let i = 1; i <= 250; i++) store.apply({ t: "transition", transition: tr(i) });
    const recent = store.getState().recent;
    expect(recent).toHaveLength(200);
    expect(recent[recent.length - 1].seq).toBe(250);
  });
});
