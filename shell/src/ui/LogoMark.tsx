import { useId, useLayoutEffect, useMemo, useRef, useState } from "react";
import logoSvg from "../assets/brand/logo.svg?raw";

/**
 * The NucleOS mark, inlined so its layers can be animated.
 *
 * Four modes: `static` is the full still logo; `boot` (11 s), `wait` (5.5 s) and `quick` (1.6 s)
 * are the looping "A1a", "A1a-short" and "F2" animations of the logo lab, ported unchanged to the
 * Web Animations API (same keyframes, delays, easings and periods).
 *
 * Owner rules, all enforced by the sequences below: the core never moves; the swirls and the inner
 * shade stay invisible while the hexagon builds, appear only once it is complete (swirls first,
 * then shade) and leave before the hexagon empties; `quick` never shows swirls or shade. With
 * `prefers-reduced-motion: reduce` the full still logo is drawn and nothing is animated.
 */

export type LogoMode = "boot" | "wait" | "quick" | "static";

export interface LogoMarkProps {
  mode: LogoMode;
  /** Edge of the square mark in px. */
  size?: number;
  className?: string;
  /**
   * Accessible name, default "NucleOS". Pass an empty string when a parent already names the mark:
   * the visual is then `aria-hidden`.
   */
  label?: string;
}

/* ------------------------------------------------------------- the SVG -- */

/**
 * The source SVG carries an inline <style> (colour variables) and style="" attributes. The packaged
 * app's CSP forbids both in injected markup, so they are resolved once, here, into plain
 * presentation attributes; the vertex big/small variants (`b-only`/`s-only`) become the `ui-logo-b`
 * and `ui-logo-s` classes defined in ui.css.
 */
function prepare(source: string): string {
  const vars = new Map<string, string>();
  const sheet = /<style>([\s\S]*?)<\/style>/.exec(source)?.[1] ?? "";
  for (const m of sheet.matchAll(/(--logo-[\w-]+):([^;}]+)/g)) vars.set(m[1], m[2].trim());
  const resolve = (v: string) => v.replace(/var\((--[\w-]+)\)/g, (whole, n: string) => vars.get(n) ?? whole);
  return source
    .replace(/<style>[\s\S]*?<\/style>/, "")
    .replace(/^\s*<svg[^>]*>/, "")
    .replace(/<\/svg>\s*$/, "")
    .replace(/\sstyle="([^"]*)"/g, (_m, css: string) =>
      css
        .split(";")
        .filter((d) => d.includes(":"))
        .map((d) => {
          const i = d.indexOf(":");
          return ` ${d.slice(0, i).trim()}="${resolve(d.slice(i + 1).trim())}"`;
        })
        .join(""),
    )
    .replace(/class="b-only"/g, 'class="ui-logo-b"')
    .replace(/class="s-only"/g, 'class="ui-logo-s"');
}

const BODY = prepare(logoSvg);
const SVG_NS = "http://www.w3.org/2000/svg";

/** The inlined markup with every id made unique, so two marks on a page never share a gradient. */
function instance(prefix: string): string {
  const body = BODY.replace(/\bid="([^"]+)"/g, (_m, i: string) => `id="${prefix}${i}"`)
    .replace(/url\(#([^)]+)\)/g, (_m, i: string) => `url(#${prefix}${i})`)
    .replace(/href="#([^"]+)"/g, (_m, i: string) => `href="#${prefix}${i}"`);
  return `<svg xmlns="${SVG_NS}" viewBox="0 0 1024 1024" class="ui-logo-svg" aria-hidden="true" focusable="false">${body}</svg>`;
}

/* ---------------------------------------------------------- animations -- */

type Props = Record<string, string | number>;
type Pt = [number, Props, string?];

const E = "cubic-bezier(.22,1,.36,1)";
const IO = "cubic-bezier(.45,0,.35,1)";
const LIN = "linear";
const K6 = [1, 2, 3, 4, 5, 6];
const K7 = [1, 2, 3, 4, 5, 6, 7];
const CX = "511.6px 509.7px";
const H0: Props = { opacity: 0 };
const H1: Props = { opacity: 1 };

function keyframes(P0: number, input: Pt[]): Keyframe[] {
  const pts = input.slice();
  if (pts[0][0] > 0) pts.unshift([0, pts[0][1]]);
  if (pts[pts.length - 1][0] < P0) pts.push([P0, pts[pts.length - 1][1]]);
  return pts.map(([t, pr, ez]) => ({ offset: Math.min(1, t / P0), easing: ez || "linear", ...pr }));
}

class Ctx {
  anims: Animation[] = [];
  constructor(
    private root: Element,
    private p: string,
    readonly P0: number,
  ) {}

  $(id: string): Element {
    const e = this.root.querySelector(`[id="${this.p}${id}"]`);
    if (!e) throw new Error(`logo element missing: ${id}`);
    return e;
  }

  private wrap(id: string): SVGGElement {
    const e = this.$(id);
    const g = document.createElementNS(SVG_NS, "g");
    g.id = `${this.p}W-${id}`;
    e.parentNode!.insertBefore(g, e);
    g.appendChild(e);
    g.style.transformBox = "fill-box";
    g.style.transformOrigin = "center";
    return g;
  }

  w(id: string): SVGElement {
    return (this.root.querySelector(`[id="${this.p}W-${id}"]`) as SVGElement | null) ?? this.wrap(id);
  }

  fill(el: Element): Element {
    const s = (el as SVGElement).style;
    s.transformBox = "fill-box";
    s.transformOrigin = "center";
    return el;
  }

  view(el: Element): Element {
    const s = (el as SVGElement).style;
    s.transformBox = "view-box";
    s.transformOrigin = CX;
    return el;
  }

  A(el: Element, pts: Pt[], phase?: number): Animation {
    const a = el.animate(keyframes(this.P0, pts), {
      duration: this.P0 * 1000,
      iterations: Infinity,
      delay: phase ? (phase - this.P0) * 1000 : 0,
      fill: "both",
    });
    this.anims.push(a);
    return a;
  }

  item(el: Element, tIn: number, dIn: number, tOut: number, dOut: number, hid: Props, shw: Props, hidOut?: Props) {
    return this.A(el, [
      [0, hid],
      [tIn, hid, E],
      [tIn + dIn, shw],
      [tOut, shw, IO],
      [tOut + dOut, hidOut || hid],
      [this.P0, hidOut || hid],
    ]);
  }

  edgePaths(k: number): Element[] {
    return ["fringe", "strand", "body", "hot"].map((l) => this.$(`edge-${k}-${l}-path`));
  }

  dashPrep(el: Element, arr: string) {
    el.setAttribute("pathLength", "1");
    (el as SVGElement).style.strokeDasharray = arr;
  }

  nodes(k: number): Element[] {
    return [this.$(`node-${k}`), this.$(`node-${k}-s`)];
  }
}

/** Swirls (soft staggered fade plus glint, swirl 1..7), as wrapped groups. */
function swirlsShow(c: Ctx, tIn: number, stag: number, d: number, tOut: number, stagOut: number, dOut: number) {
  for (const k of K7) {
    const w = c.view(c.w(`swirl-${k}`));
    const i = tIn + stag * (k - 1);
    const o = tOut + stagOut * (k - 1);
    const h: Props = { opacity: 0, transform: "scale(.97)" };
    const s: Props = { opacity: 1, transform: "scale(1)" };
    c.A(w, [[0, h], [i, h, IO], [i + d, s], [o, s, IO], [o + dOut, h], [c.P0, h]]);
    const g = c.w(`swirl-${k}-glow`);
    c.A(g, [
      [0, { opacity: 0.55 }],
      [i, { opacity: 0.55 }, IO],
      [i + d * 0.6, H1, IO],
      [i + d + 0.6, { opacity: 0.8 }],
      [c.P0, { opacity: 0.8 }],
    ]);
  }
}

function shadeShow(c: Ctx, tIn: number, d: number, tOut: number, dOut: number) {
  c.A(c.w("inner-shade"), [[0, H0], [tIn, H0, IO], [tIn + d, H1], [tOut, H1, IO], [tOut + dOut, H0], [c.P0, H0]]);
}

function hideShimmer(c: Ctx) {
  for (const k of K7) c.w(`swirl-${k}`).style.opacity = "0";
  c.w("inner-shade").style.opacity = "0";
}

const HID = (s: number): Props => ({ opacity: 0, transform: `scale(${s})` });
const SHOWN: Props = { opacity: 1, transform: "scale(1)" };

/** A1a: edge-by-edge draw-on, core static; swirls and shade only once the hexagon is complete. */
function a1a(c: Ctx) {
  const S = 0.8;
  const O = 9.0;
  for (const k of K6) {
    const a = 0.3 + (k - 1) * S;
    for (const n of c.nodes(k)) {
      c.fill(n);
      c.item(n, a, 0.45, O, 1, HID(0.55), SHOWN, HID(1));
    }
    c.item(c.w(`node-halo-${k}`), a, 0.5, O, 1, H0, H1);
    c.A(c.$(`edge-${k}`), [[0, H0], [a + 0.1, H0], [a + 0.14, H1], [O, H1], [O + 1, H0], [c.P0, H0]]);
    c.A(c.w(`edge-halo-${k}`), [[0, H0], [a + 0.1, H0], [a + 0.75, H1, IO], [O, H1], [O + 1, H0], [c.P0, H0]]);
    for (const p of c.edgePaths(k)) {
      c.dashPrep(p, "1 1");
      c.A(p, [
        [0, { strokeDashoffset: 1 }],
        [a + 0.1, { strokeDashoffset: 1 }, E],
        [a + 0.75, { strokeDashoffset: 0 }],
        [c.P0, { strokeDashoffset: 0 }],
      ]);
    }
  }
  /* complete ~5.1: swirls 5.2-6.3, shade 6.4-7.0, hold, shade out 8.2, swirls out 8.4-8.9, hexagon empties from 9.0 */
  swirlsShow(c, 5.2, 0.1, 0.5, 8.4, 0.05, 0.4);
  shadeShow(c, 6.4, 0.6, 8.2, 0.4);
}

/** A1a-short: all A1a phases in about 5.5 s. */
function a1aShort(c: Ctx) {
  const S = 0.32;
  const O = 4.6;
  for (const k of K6) {
    const a = 0.2 + (k - 1) * S;
    for (const n of c.nodes(k)) {
      c.fill(n);
      c.item(n, a, 0.25, O, 0.6, HID(0.55), SHOWN, HID(1));
    }
    c.item(c.w(`node-halo-${k}`), a, 0.3, O, 0.6, H0, H1);
    c.A(c.$(`edge-${k}`), [[0, H0], [a + 0.04, H0], [a + 0.06, H1], [O, H1], [O + 0.6, H0], [c.P0, H0]]);
    c.A(c.w(`edge-halo-${k}`), [[0, H0], [a + 0.04, H0], [a + 0.4, H1, IO], [O, H1], [O + 0.6, H0], [c.P0, H0]]);
    for (const p of c.edgePaths(k)) {
      c.dashPrep(p, "1 1");
      c.A(p, [
        [0, { strokeDashoffset: 1 }],
        [a + 0.04, { strokeDashoffset: 1 }, E],
        [a + 0.4, { strokeDashoffset: 0 }],
        [c.P0, { strokeDashoffset: 0 }],
      ]);
    }
  }
  swirlsShow(c, 2.3, 0.06, 0.3, 4.1, 0.03, 0.25);
  shadeShow(c, 3.0, 0.35, 4.0, 0.25);
}

/** F2: the ring draws on edge by edge (0-.9 s), holds, erases in the same direction (1.0-1.6 s). */
function f2(c: Ctx) {
  const P = c.P0;
  hideShimmer(c);
  for (const k of K6) {
    const a = (k - 1) * 0.15;
    const e = 1.0 + (k - 1) * 0.1;
    for (const n of c.nodes(k)) {
      c.fill(n);
      c.item(n, a, 0.2, e, 0.2, HID(0.55), SHOWN);
    }
    c.item(c.w(`node-halo-${k}`), a, 0.2, e, 0.2, H0, H1);
    c.A(c.$(`edge-${k}`), [[0, H0], [a + 0.01, H0], [a + 0.02, H1], [e + 0.1, H1], [e + 0.12, H0], [P, H0]]);
    c.A(c.w(`edge-halo-${k}`), [[0, H0], [a + 0.02, H0], [a + 0.25, H1, IO], [e, H1], [e + 0.2, H0, IO], [P, H0]]);
    for (const p of c.edgePaths(k)) {
      c.dashPrep(p, "1 1");
      c.A(p, [
        [0, { strokeDashoffset: 1 }],
        [a, { strokeDashoffset: 1 }, LIN],
        [a + 0.15, { strokeDashoffset: 0 }],
        [e, { strokeDashoffset: 0 }, LIN],
        [e + 0.1, { strokeDashoffset: -1 }],
        [P, { strokeDashoffset: -1 }],
      ]);
    }
  }
}

const SEQUENCES: Record<Exclude<LogoMode, "static">, { P0: number; fn: (c: Ctx) => void }> = {
  boot: { P0: 11, fn: a1a },
  wait: { P0: 5.5, fn: a1aShort },
  quick: { P0: 1.6, fn: f2 },
};

/* ----------------------------------------------------------- component -- */

function hasMatchMedia(): boolean {
  return typeof window !== "undefined" && typeof window.matchMedia === "function";
}

function prefersReducedMotion(): boolean {
  return hasMatchMedia() && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
}

function useReducedMotion(): boolean {
  const [reduced, setReduced] = useState(prefersReducedMotion);
  useLayoutEffect(() => {
    if (!hasMatchMedia()) return;
    const q = window.matchMedia("(prefers-reduced-motion: reduce)");
    const on = () => setReduced(q.matches);
    on();
    q.addEventListener?.("change", on);
    return () => q.removeEventListener?.("change", on);
  }, []);
  return reduced;
}

export function LogoMark({ mode, size = 48, className, label }: LogoMarkProps) {
  const prefix = `logo${useId().replace(/[^A-Za-z0-9]/g, "")}-`;
  const reduced = useReducedMotion();
  const host = useRef<HTMLSpanElement>(null);
  // Small vertex variant: every size up to 64 px, which also covers `quick` at 24..64 px.
  const small = size <= 64;
  const animated = mode !== "static" && !reduced;
  const html = useMemo(() => instance(prefix), [prefix]);

  useLayoutEffect(() => {
    const el = host.current;
    if (!el) return;
    el.innerHTML = html;
    if (!animated || mode === "static" || typeof Element.prototype.animate !== "function") return;
    const { P0, fn } = SEQUENCES[mode];
    const c = new Ctx(el, prefix, P0);
    try {
      fn(c);
    } catch (err) {
      console.error(`LogoMark ${mode}: ${String(err)}`);
    }
    return () => {
      for (const a of c.anims) a.cancel();
    };
  }, [html, mode, animated, prefix]);

  const named = label !== "";
  return (
    <span
      ref={host}
      className={["ui-logo", small ? "ui-logo-small" : "", className].filter(Boolean).join(" ")}
      style={{ width: size, height: size }}
      role={named ? "img" : undefined}
      aria-label={named ? (label ?? "NucleOS") : undefined}
      aria-busy={named && animated ? true : undefined}
      aria-hidden={named ? undefined : true}
      data-mode={animated ? mode : "static"}
    />
  );
}
