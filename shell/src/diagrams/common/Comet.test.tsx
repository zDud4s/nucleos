import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { COMET_MS, CometLayer } from "./Comet";
import { DvRoot } from "./Pause";
import { createOpsStore } from "./opsStore";
import type { OpsSnapshot, OpsTransition } from "./opsTypes";

const NOW = Date.parse("2026-12-14T10:00:00Z");
const snap = (seq: number): OpsSnapshot => ({ seq, stages: [] });
const tr = (seq: number, ageMs = 0): OpsTransition => ({
  seq,
  entity_kind: "task",
  id: `t${seq}`,
  from: null,
  to: "running",
  cause: null,
  run_id: null,
  at: new Date(NOW - ageMs).toISOString(),
});
const D = "M0 0 L40 0";

beforeEach(() => void vi.useFakeTimers());
afterEach(() => {
  cleanup();
  vi.useRealTimers();
});

function mount(opts: { paused?: boolean; resolve?: (r: OpsTransition) => string | null; seed?: boolean } = {}) {
  const store = createOpsStore(() => NOW);
  if (opts.seed !== false) {
    store.apply({ t: "snapshot", snapshot: snap(1) });
    store.apply({ t: "transition", transition: tr(2) }); // happened before the layer exists
  }
  const resolve = opts.resolve ?? (() => D);
  const view = render(
    <DvRoot paused={opts.paused}>
      <svg>
        <CometLayer store={store} resolve={resolve} />
      </svg>
    </DvRoot>,
  );
  const comets = () => view.container.querySelectorAll("[data-comet]");
  return { store, view, comets, resolve };
}

describe("CometLayer", () => {
  it("does not fire on mount, even with state already in the store", () => {
    const { comets } = mount();
    expect(comets()).toHaveLength(0);
  });

  it("does not fire when the layer re-renders or a link is recreated", () => {
    const { store, view, comets } = mount();
    const next = (r: OpsTransition) => `${D} M${r.seq} 0`;
    view.rerender(
      <DvRoot>
        <svg>
          <CometLayer store={store} resolve={next} />
          <path d={D} />
        </svg>
      </DvRoot>,
    );
    expect(comets()).toHaveLength(0);
  });

  it("does not fire for a snapshot (navigation, reconnect)", () => {
    const { store, comets } = mount();
    act(() => store.apply({ t: "snapshot", snapshot: snap(40) }));
    expect(comets()).toHaveLength(0);
  });

  it("fires one comet per real transition, once", () => {
    const { store, comets } = mount();
    act(() => store.apply({ t: "transition", transition: tr(3) }));
    expect(comets()).toHaveLength(1);
    expect(comets()[0].getAttribute("data-comet")).toBe("3");
    expect(comets()[0].getAttribute("class")).toBe("dv-comet");
    act(() => store.apply({ t: "transition", transition: tr(3) })); // same seq again: nothing new
    expect(comets()).toHaveLength(1);
    act(() => store.apply({ t: "transition", transition: tr(4) }));
    expect(comets()).toHaveLength(2);
  });

  it("is gone after its single pass (animationend), and after a safety timer", () => {
    const { store, comets } = mount();
    act(() => store.apply({ t: "transition", transition: tr(3) }));
    fireEvent.animationEnd(comets()[0]);
    expect(comets()).toHaveLength(0);

    act(() => store.apply({ t: "transition", transition: tr(4) }));
    expect(comets()).toHaveLength(1);
    act(() => void vi.advanceTimersByTime(COMET_MS + 200));
    expect(comets()).toHaveLength(0);
  });

  it("a comet lasts about 1.2 s", () => {
    expect(COMET_MS).toBe(1200);
  });

  it("starts nothing while paused", () => {
    const { store, comets, view } = mount({ paused: true });
    expect(view.container.querySelector(".dv-root")?.getAttribute("data-paused")).toBe("true");
    act(() => store.apply({ t: "transition", transition: tr(3) }));
    expect(comets()).toHaveLength(0);
  });

  it("keeps what is running while paused instead of retiring it", () => {
    const store = createOpsStore(() => NOW);
    store.apply({ t: "snapshot", snapshot: snap(1) });
    const tree = (paused: boolean) => (
      <DvRoot paused={paused}>
        <svg>
          <CometLayer store={store} resolve={() => D} />
        </svg>
      </DvRoot>
    );
    const view = render(tree(false));
    act(() => store.apply({ t: "transition", transition: tr(2) }));
    view.rerender(tree(true));
    act(() => void vi.advanceTimersByTime(COMET_MS * 3));
    expect(view.container.querySelectorAll("[data-comet]")).toHaveLength(1);
    view.rerender(tree(false));
    act(() => void vi.advanceTimersByTime(COMET_MS * 2));
    expect(view.container.querySelectorAll("[data-comet]")).toHaveLength(0);
  });

  it("draws nothing for a transition with no link", () => {
    const { store, comets } = mount({ resolve: () => null });
    act(() => store.apply({ t: "transition", transition: tr(3) }));
    expect(comets()).toHaveLength(0);
  });

  it("ignores a stale transition (catch-up)", () => {
    const { store, comets } = mount();
    act(() => store.apply({ t: "transition", transition: tr(3, 60_000) }));
    expect(comets()).toHaveLength(0);
  });

  it("stops listening when unmounted", () => {
    const { store, view } = mount();
    view.unmount();
    expect(() => act(() => store.apply({ t: "transition", transition: tr(3) }))).not.toThrow();
  });
});
