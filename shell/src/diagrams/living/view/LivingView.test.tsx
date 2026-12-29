// @vitest-environment happy-dom
import { act, cleanup, fireEvent, render } from "@testing-library/react";
import { useState } from "react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { NOW_MARK, type LivingData, type LivingFeed, type LivingRoute } from "../types";
import type { LivingEngine } from "./engine";
import { LivingView } from "./LivingView";
import { feedOf, NOW, picture, stubFrames, stubMotion, stubSurface } from "./testing";

let frames: ReturnType<typeof stubFrames>;

beforeEach(() => {
  localStorage.clear();
  stubSurface();
  frames = stubFrames();
  stubMotion(false);
});
afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  vi.unstubAllGlobals();
});

function mount(feed: LivingFeed, start: LivingRoute = {}) {
  let engine!: LivingEngine;
  const routes: LivingRoute[] = [];
  function Page({ feed }: { feed: LivingFeed }) {
    const [route, setRoute] = useState(start);
    return (
      <LivingView
        feed={feed}
        route={route}
        onRoute={(r) => {
          routes.push(r);
          setRoute(r);
        }}
        onEngine={(e) => (engine = e)}
      />
    );
  }
  const view = render(<Page feed={feed} />);
  return {
    ...view,
    routes,
    engine: () => engine,
    feed: (next: LivingFeed) => act(() => view.rerender(<Page feed={next} />)),
    crumbs: () => [...view.container.querySelectorAll(".living-crumbs button")].map((b) => b.textContent),
  };
}

/** One project whose only run is the one given, or none. */
function one(running: boolean): LivingData {
  const data = picture(1, { trees: 1, branches: 1 });
  if (!running) data.projects[0].trees[0].branches[0].runs = [];
  return data;
}

describe("LivingView", () => {
  it("names the canvas and draws without error", () => {
    const v = mount(feedOf(picture(6)));
    expect(v.getByRole("img").getAttribute("aria-label")).toContain("NucleOS");
    expect(v.getByRole("img").getAttribute("tabindex")).toBe("0");
    act(() => frames.run());
    expect(v.container.querySelector(".living-asof")!.textContent).toBe("live");
  });

  it("goes in through the address and out again with Escape, one level at a time", () => {
    const v = mount(feedOf(picture(2)), { project: "proj0", tree: "proj0-t0", branch: "k0" });
    act(() => frames.run());
    expect(v.crumbs()).toEqual(["NucleOS", "Project 0", "Tree 0 of proj0", "branch k0"]);
    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.keyDown(window, { key: "Escape" });
    fireEvent.keyDown(window, { key: "Escape" });
    expect(v.routes).toEqual([{ project: "proj0", tree: "proj0-t0" }, { project: "proj0" }, {}]);
    expect(v.crumbs()).toEqual(["NucleOS"]);
  });

  it("changes the time window through its buttons", () => {
    const v = mount(feedOf(picture(1)), { project: "proj0" });
    fireEvent.click(v.getByRole("button", { name: "3 d" }));
    fireEvent.click(v.getByRole("button", { name: "24 h" }));
    expect(v.routes).toEqual([{ project: "proj0", range: "3d" }, { project: "proj0" }]);
  });

  it("goes in on a click on a project", () => {
    stubMotion(true);
    const v = mount(feedOf(picture(1)));
    const e = v.engine().state;
    const m = e.L!.by.get("p:proj0")!;
    act(() => frames.run());
    fireEvent.click(v.getByRole("img"), { clientX: e.g.cx + m.x, clientY: e.g.cy + m.y });
    expect(v.routes).toEqual([{ project: "proj0" }]);
  });

  it("says so for an address nothing answers to", () => {
    const v = mount(feedOf(picture(1)), { project: "nowhere" });
    expect(v.engine().state.M!.model.level).toBe("none");
    expect(v.crumbs()).toEqual(["NucleOS", "nowhere"]);
    act(() => frames.run());
  });

  it("paints every level and the transitions between them", () => {
    const v = mount(feedOf(picture(2, { trees: 14, done: 3 })));
    const e = v.engine().state;
    const at = performance.now();
    for (const route of [{ project: "proj0" }, { project: "proj0", tree: "proj0-t0" }, {}]) {
      act(() => v.engine().setRoute(route));
      expect(e.trans).not.toBeNull();
      act(() => frames.run(at + 200));
      act(() => frames.run(at + 60_000));
      expect(e.trans).toBeNull();
      act(() => frames.run(at + 60_016));
    }
  });

  it("reads the now mark as the clock of the feed", () => {
    const data = picture(1);
    data.projects[0].trees[0].since = NOW_MARK;
    const v = mount(feedOf(data));
    expect(v.engine().state.data!.projects[0].trees[0].since).toBe(NOW);
    expect(data.projects[0].trees[0].since).toBe(NOW_MARK);
  });

  it("sends light out when something starts and in when it finishes, and none on first load", () => {
    const v = mount(feedOf(one(true)));
    const e = v.engine().state;
    expect(e.pulses).toEqual([]);
    v.feed(feedOf(one(false)));
    expect(e.pulses.map((p) => p.dir)).toEqual([-1]);
    e.pulses = [];
    v.feed(feedOf(one(true)));
    expect(e.pulses.map((p) => p.dir)).toEqual([1]);
  });

  it("sends no light for what was only not read yet", () => {
    const v = mount(feedOf(one(false), { age: null }));
    v.feed(feedOf(one(true)));
    expect(v.engine().state.pulses).toEqual([]);
  });

  it("holds still when motion is reduced", () => {
    stubMotion(true);
    const v = mount(feedOf(one(false)));
    v.feed(feedOf(one(true)));
    expect(v.engine().state.pulses).toEqual([]);
  });

  it("freezes a picture that is old or has no daemon, and keeps it", () => {
    const v = mount(feedOf(one(true)));
    v.feed(feedOf(undefined, { down: true, age: 40 }));
    const e = v.engine().state;
    expect(e.data).not.toBeNull();
    expect(e.stale).toBe(true);
    expect(v.container.querySelector(".living-stale .living-asof")!.textContent).toBe("NucleOS not running");
  });

  it("stops painting while the page is hidden and takes what changed as old news", () => {
    const v = mount(feedOf(one(false)));
    const hidden = vi.spyOn(document, "hidden", "get").mockReturnValue(true);
    act(() => void document.dispatchEvent(new Event("visibilitychange")));
    expect(frames.pending()).toBe(0);
    v.feed(feedOf(one(true)));
    hidden.mockReturnValue(false);
    act(() => void document.dispatchEvent(new Event("visibilitychange")));
    expect(v.engine().state.pulses).toEqual([]);
    expect(frames.pending()).toBe(1);
  });

  it("leaves nothing behind when it is unmounted", () => {
    const added = vi.spyOn(window, "addEventListener");
    const v = mount(feedOf(picture(1)), { project: "proj0" });
    const signal = (added.mock.calls.find((c) => c[0] === "keydown")![2] as AddEventListenerOptions).signal!;
    v.unmount();
    expect(frames.pending()).toBe(0);
    expect(signal.aborted).toBe(true);
    fireEvent.keyDown(window, { key: "Escape" });
    expect(v.routes).toEqual([]);
  });
});
