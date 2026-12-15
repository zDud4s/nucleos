import { cleanup, render } from "@testing-library/react";
import type { ReactNode } from "react";
import { afterEach, describe, expect, it } from "vitest";
import { FUTURE_DASH, LINK_BLOCKED, LINK_NEUTRAL, STATE_HUE } from "./encoding";
import { Glyph, LinkPath, OuterArc, Waves } from "./encoding.tsx";

afterEach(cleanup);

const svg = (node: ReactNode) => render(<svg>{node}</svg>).container;

describe("LinkPath", () => {
  it("draws one neutral octilinear path with no arrow and no dash", () => {
    const c = svg(<LinkPath from={{ x: 0, y: 0 }} to={{ x: 100, y: 40 }} />);
    const path = c.querySelector("path")!;
    expect(path.getAttribute("stroke")).toBe(LINK_NEUTRAL);
    expect(path.getAttribute("stroke-dasharray")).toBeNull();
    expect(path.getAttribute("marker-end")).toBeNull();
    expect(path.getAttribute("marker-start")).toBeNull();
    expect(path.getAttribute("d")).toMatch(/^M0 0/);
    expect(c.querySelector("marker")).toBeNull();
  });

  it("takes the blocked colour only when blocked", () => {
    const c = svg(<LinkPath from={{ x: 0, y: 0 }} to={{ x: 50, y: 0 }} blocked />);
    expect(c.querySelector("path")!.getAttribute("stroke")).toBe(LINK_BLOCKED);
    expect(c.querySelector("g")!.getAttribute("data-blocked")).toBe("true");
  });

  it("fades its ends in a mask, never in the colour", () => {
    const c = svg(<LinkPath from={{ x: 0, y: 0 }} to={{ x: 100, y: 0 }} />);
    const path = c.querySelector("path")!;
    expect(path.getAttribute("mask")).toMatch(/^url\(#dv-fade-/);
    const stops = [...c.querySelectorAll("linearGradient stop")];
    expect(stops.length).toBeGreaterThan(1);
    for (const stop of stops) expect(stop.getAttribute("stop-color")).toBe("#fff");
    // the gradient is only referenced from the mask, not from the stroke
    expect(path.getAttribute("stroke")).not.toMatch(/url/);
  });

  it("dashes only a future link", () => {
    const c = svg(<LinkPath from={{ x: 0, y: 0 }} to={{ x: 50, y: 0 }} future />);
    expect(c.querySelector("path")!.getAttribute("stroke-dasharray")).toBe(FUTURE_DASH);
  });

  it("gives two links distinct mask ids", () => {
    const c = svg(
      <>
        <LinkPath from={{ x: 0, y: 0 }} to={{ x: 50, y: 0 }} />
        <LinkPath from={{ x: 0, y: 10 }} to={{ x: 50, y: 10 }} />
      </>,
    );
    const ids = [...c.querySelectorAll("mask")].map((m) => m.id);
    expect(new Set(ids).size).toBe(2);
  });
});

describe("OuterArc", () => {
  it("draws ticks: a path per phase, the first `done` filled", () => {
    const c = svg(<OuterArc cx={50} cy={50} r={30} state="running" kind="ticks" phases={4} done={1} />);
    const ticks = c.querySelectorAll("[data-tick]");
    expect(ticks).toHaveLength(4);
    expect([...ticks].map((t) => t.getAttribute("data-tick"))).toEqual(["filled", "empty", "empty", "empty"]);
    expect(c.querySelector("[data-track]")).toBeNull();
    expect(ticks[0].getAttribute("stroke")).toBe(STATE_HUE.running);
  });

  it("makes the rescue tick thicker", () => {
    const c = svg(<OuterArc cx={50} cy={50} r={30} state="red" kind="ticks" phases={3} done={2} rescue />);
    const widths = [...c.querySelectorAll("[data-tick]")].map((t) => Number(t.getAttribute("stroke-width")));
    expect(widths[2]).toBeGreaterThan(widths[0]);
    expect(widths[0]).toBe(widths[1]);
  });

  it("draws a continuous track as a rail plus a fill, no tick marks", () => {
    const c = svg(<OuterArc cx={50} cy={50} r={30} state="waiting" kind="track" fraction={0.4} />);
    expect(c.querySelector('[data-track="rail"]')).not.toBeNull();
    expect(c.querySelector('[data-track="fill"]')).not.toBeNull();
    expect(c.querySelector("[data-tick]")).toBeNull();
  });

  it("working=segment adds one rotating ~60° piece", () => {
    const c = svg(<OuterArc cx={50} cy={50} r={30} state="running" kind="track" working="segment" />);
    const seg = c.querySelectorAll("[data-segment]");
    expect(seg).toHaveLength(1);
    expect(seg[0].getAttribute("class")).toBe("dv-working-segment");
  });

  it("working=tip puts an advancing tip on the fill, with no rotation", () => {
    const c = svg(<OuterArc cx={50} cy={50} r={30} state="running" kind="track" fraction={0.25} working="tip" />);
    expect(c.querySelector("[data-tip]")).not.toBeNull();
    expect(c.querySelector("[data-segment]")).toBeNull();
  });

  it("stuck is orange and frozen: no segment and no tip", () => {
    for (const working of ["segment", "tip"] as const) {
      const c = svg(<OuterArc cx={50} cy={50} r={30} state="stuck" kind="track" fraction={0.5} working={working} />);
      expect(c.querySelector("[data-segment]")).toBeNull();
      expect(c.querySelector("[data-tip]")).toBeNull();
      expect(c.querySelector('[data-track="fill"]')!.getAttribute("stroke")).toBe(STATE_HUE.stuck);
    }
  });

  it("is dashed only when it is not real yet", () => {
    const real = svg(<OuterArc cx={50} cy={50} r={30} state="neutral" kind="ticks" phases={3} done={0} />);
    for (const p of real.querySelectorAll("path")) expect(p.getAttribute("stroke-dasharray")).toBeNull();
    cleanup();
    const future = svg(<OuterArc cx={50} cy={50} r={30} state="neutral" kind="ticks" phases={3} done={0} real={false} />);
    for (const p of future.querySelectorAll("path")) expect(p.getAttribute("stroke-dasharray")).toBe(FUTURE_DASH);
  });

  it("never paints with the selection cyan", () => {
    for (const state of Object.keys(STATE_HUE) as Array<keyof typeof STATE_HUE>) {
      const c = svg(<OuterArc cx={50} cy={50} r={30} state={state} kind="track" fraction={0.5} />);
      expect(c.innerHTML.toLowerCase()).not.toContain("#4fd1e0");
      cleanup();
    }
  });
});

describe("Waves and Glyph", () => {
  it("waves are amber rings with the wave class", () => {
    const c = svg(<Waves cx={10} cy={10} r={8} />);
    const rings = c.querySelectorAll("circle.dv-wave");
    expect(rings.length).toBeGreaterThan(0);
    for (const ring of rings) expect(ring.getAttribute("stroke")).toBe(STATE_HUE.waiting);
  });

  it("a glyph is one of ✓ ✕ ? or +k", () => {
    const c = svg(
      <>
        <Glyph x={0} y={0} kind="done" />
        <Glyph x={0} y={0} kind="failed" />
        <Glyph x={0} y={0} kind="question" />
        <Glyph x={0} y={0} kind="plus" k={3} />
      </>,
    );
    expect([...c.querySelectorAll("text")].map((t) => t.textContent)).toEqual(["✓", "✕", "?", "+3"]);
  });
});
