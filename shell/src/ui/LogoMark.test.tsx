import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { render } from "@testing-library/react";
import { LogoMark } from "./LogoMark";

type Call = { el: Element; frames: Keyframe[]; opts: KeyframeAnimationOptions };

let calls: Call[] = [];
let cancelled = 0;

function ids(container: Element): string[] {
  return [...container.querySelectorAll("[id]")].map((e) => e.id);
}

beforeEach(() => {
  calls = [];
  cancelled = 0;
  Object.defineProperty(Element.prototype, "animate", {
    configurable: true,
    writable: true,
    value(this: Element, frames: Keyframe[], opts: KeyframeAnimationOptions) {
      calls.push({ el: this, frames, opts });
      return { cancel: () => void cancelled++ };
    },
  });
});

afterEach(() => {
  // @ts-expect-error -- remove the stub so other files see jsdom as it is
  delete Element.prototype.animate;
  vi.unstubAllGlobals();
});

describe("LogoMark", () => {
  it("draws the still logo, named, without animating", () => {
    const { container, getByRole } = render(<LogoMark mode="static" />);
    expect(getByRole("img").getAttribute("aria-label")).toBe("NucleOS");
    expect(container.querySelector("svg")).not.toBeNull();
    expect(container.querySelector("[id$='swirl-1']")).not.toBeNull();
    expect(calls).toHaveLength(0);
  });

  it.each([
    ["boot", 11000],
    ["wait", 5500],
    ["quick", 1600],
  ] as const)("%s loops its sequence over the matching period", (mode, ms) => {
    const { container, getByRole } = render(<LogoMark mode={mode} />);
    expect(calls.length).toBeGreaterThan(0);
    for (const c of calls) {
      expect(c.opts.duration).toBe(ms);
      expect(c.opts.iterations).toBe(Infinity);
    }
    expect(getByRole("img").getAttribute("aria-busy")).toBe("true");
    expect(container.querySelector("svg")).not.toBeNull();
  });

  it("keeps ids unique across two instances", () => {
    const { container } = render(
      <>
        <LogoMark mode="static" />
        <LogoMark mode="static" />
      </>,
    );
    const all = ids(container);
    expect(all.length).toBeGreaterThan(100);
    expect(new Set(all).size).toBe(all.length);
    for (const el of container.querySelectorAll("[fill^='url(']")) {
      const ref = /url\(#([^)]+)\)/.exec(el.getAttribute("fill")!)![1];
      expect(container.querySelector(`[id="${ref}"]`)).not.toBeNull();
    }
  });

  it("draws the still logo and animates nothing under reduced motion", () => {
    vi.stubGlobal("matchMedia", (q: string) => ({
      matches: q.includes("reduce"),
      addEventListener: () => {},
      removeEventListener: () => {},
    }));
    const { container } = render(<LogoMark mode="boot" />);
    expect(calls).toHaveLength(0);
    expect(container.querySelector("[data-mode]")!.getAttribute("data-mode")).toBe("static");
    expect(container.querySelector("svg")).not.toBeNull();
  });

  it("never animates the core", () => {
    for (const mode of ["boot", "wait", "quick"] as const) {
      calls = [];
      const { container, unmount } = render(<LogoMark mode={mode} />);
      const core = container.querySelector("[id$='-core']:not([id*='swirl'])")!;
      expect(core).not.toBeNull();
      for (const c of calls) expect(core === c.el || core.contains(c.el) || c.el.contains(core)).toBe(false);
      unmount();
    }
  });

  it("quick never shows swirls or shade; the long modes hide them first", () => {
    const { container } = render(<LogoMark mode="quick" />);
    const swirl = container.querySelector("[id$='W-swirl-1']") as SVGElement;
    expect(swirl.style.opacity).toBe("0");
    const shade = container.querySelector("[id$='W-inner-shade']") as SVGElement;
    expect(shade.style.opacity).toBe("0");
    expect(calls.some((c) => c.el === swirl || c.el === shade)).toBe(false);
  });

  it("applies the small variant up to 64 px and cancels on unmount", () => {
    const small = render(<LogoMark mode="quick" size={32} />);
    expect(small.container.querySelector(".ui-logo-small")).not.toBeNull();
    small.unmount();
    expect(cancelled).toBeGreaterThan(0);
    const big = render(<LogoMark mode="static" size={160} />);
    expect(big.container.querySelector(".ui-logo-small")).toBeNull();
  });

  it("hides the visual from assistive tech when a parent names it", () => {
    const { container } = render(<LogoMark mode="static" label="" />);
    const root = container.firstElementChild!;
    expect(root.getAttribute("aria-hidden")).toBe("true");
    expect(root.getAttribute("role")).toBeNull();
  });
});
