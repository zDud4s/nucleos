// The operation room's canvas engine, lifted from `camadas.html` v18 (`engine` and the wheel/drag/transition
// code of `UI`). It draws a `Scene` into an <svg> with the prototype's numbers: five-slot nodes, fix ticks and
// phase arcs, the "work in progress" sweep, the owner ripple, fade-end links with a comet per real event, the
// camera (fit, pan, wheel zoom with a hysteresis between levels) and the grow-out-of-the-node transition.
import { BEND, rpath } from "./metro";
import { FIX_CAP, TONECOL, esc, trunc, ageS, type SNode, type Scene } from "./types";

const NS = "http://www.w3.org/2000/svg";
const mk = <K extends keyof SVGElementTagNameMap>(t: K): SVGElementTagNameMap[K] => document.createElementNS(NS, t);

const PULSE_MS = 1200;
// The smallest SVG text is 11px (room.css), so a scene is never drawn below its natural size: a canvas too
// narrow for it pans instead of shrinking it.
const MINS = 1;
const MAXS = 1.2;

/** The scale that fits a `bw`×`bh` scene into a `cw`×`ch` canvas without taking text under 11px. */
export function fitScale(cw: number, ch: number, bw: number, bh: number): number {
  return Math.max(MINS, Math.min(cw / bw, ch / bh, MAXS));
}
const ZIN = 2.2;
const ZOUT = 0.85;
const ZFREE = 3.2;

interface Live {
  el: SVGGElement;
  x: number;
  y: number;
  s: number;
  tx: number;
  ty: number;
  sig: Record<string, string>;
  slots: Record<string, SVGGElement>;
  ti: SVGTitleElement;
  tt?: string;
  cls?: string;
  dying: boolean;
  n: SNode;
}

interface EdgeEl {
  el: SVGGElement;
  core: SVGElement;
  gl: SVGElement;
  cr: SVGElement;
  ti: SVGTitleElement;
  gid: string;
  gr: SVGLinearGradientElement;
  P?: boolean;
  a?: string | null;
  pa?: { x: number; y: number } | null;
  b?: string;
  o?: number;
  flat?: boolean;
  blocked?: boolean;
  base?: string;
  hotc?: string;
  curc?: string | null;
  t0?: number;
  d?: string;
  len?: number;
}

export interface EngineHandlers {
  /** A node with a `go` was clicked or zoomed into. */
  onGo(go: string[], key: string): void;
  /** Wheel/Esc/double-click asked to go up one level. */
  onUp(): void;
  onUnfold(): void;
  onAnswer(ans: [string, number]): void;
  onHover(node: SNode | null): void;
}

const TONES_FIX = "var(--border-strong)";

function fixTicks(n: SNode) {
  const f = n.fixd as { v: number; rescue: boolean };
  const gs = 0.22;
  const gb = 0.7;
  const seg = (2 * Math.PI - 3 * gs - 2 * gb) / (FIX_CAP + 1);
  const t: { a0: number; a1: number; on: boolean; w: number }[] = [];
  let a = -Math.PI / 2 + gb / 2;
  for (let i = 0; i <= FIX_CAP; i++) {
    const r = i === FIX_CAP;
    t.push({ a0: a, a1: a + seg, on: r ? !!f.rescue : i < f.v, w: r ? 4 : 2.2 });
    a += seg + (i === FIX_CAP - 1 ? gb : gs);
  }
  return t;
}

const f2 = (x: number) => x.toFixed(2);

function arcSvg(n: SNode): string {
  const col = TONECOL[n.hue] || "var(--text-faint)";
  if (n.fixd) {
    const rr = n.r + 4.5;
    return fixTicks(n)
      .map(
        (k) =>
          `<path class="arc" d="M${f2(rr * Math.cos(k.a0))} ${f2(rr * Math.sin(k.a0))}A${rr} ${rr} 0 0 1 ${f2(rr * Math.cos(k.a1))} ${f2(rr * Math.sin(k.a1))}" style="stroke:${k.on ? col : TONES_FIX};stroke-width:${k.w}"/>`,
      )
      .join("");
  }
  const p = n.prog;
  if (!p) return "";
  if (p.steps) {
    const k = p.steps;
    const gap = k > 4 ? 0.25 : 0.35;
    const sg = (2 * Math.PI) / k;
    const rr = n.r + 4.5;
    let o = "";
    for (let i = 0; i < k; i++) {
      const a0 = -Math.PI / 2 + i * sg + gap / 2;
      const a1 = a0 + sg - gap;
      o += `<path class="arc" d="M${f2(rr * Math.cos(a0))} ${f2(rr * Math.sin(a0))}A${rr} ${rr} 0 ${a1 - a0 > Math.PI ? 1 : 0} 1 ${f2(rr * Math.cos(a1))} ${f2(rr * Math.sin(a1))}" style="stroke:${i < p.v ? col : TONES_FIX}"/>`;
    }
    return o;
  }
  const rt = n.r + 4;
  const C = 2 * Math.PI * rt;
  return (
    `<circle class="trk" r="${rt}"/>` +
    (p.v > 0.001
      ? `<circle class="arc" r="${rt}" transform="rotate(-90)" style="stroke:${col};stroke-dasharray:${f2(C * Math.min(1, p.v))} ${f2(C)}"/>`
      : "")
  );
}

function wipSvg(n: SNode): string {
  if (!n.busy) return "";
  const col = TONECOL[n.hue] || "var(--text-faint)";
  const p = n.prog && !n.prog.deplete ? n.prog : null;
  const frozen = !!n.stalled;
  const ap = (r: number, a0: number, a1: number) =>
    `M${f2(r * Math.cos(a0))} ${f2(r * Math.sin(a0))}A${r} ${r} 0 ${a1 - a0 > Math.PI ? 1 : 0} 1 ${f2(r * Math.cos(a1))} ${f2(r * Math.sin(a1))}`;
  let tipA: number | null = null;
  let rr = n.r + 4;
  let span = 0;
  if (n.fixd) {
    rr = n.r + 4.5;
    const on = fixTicks(n)
      .filter((k) => k.on)
      .pop();
    if (on) {
      tipA = on.a1;
      span = on.a1 - on.a0;
    }
  } else if (p) {
    if (p.steps) {
      const k = p.steps;
      const gap = k > 4 ? 0.25 : 0.35;
      const sg = (2 * Math.PI) / k;
      const seg = sg - gap;
      rr = n.r + 4.5;
      if (p.v > 0) {
        span = seg;
        tipA = -Math.PI / 2 + (p.v - 1) * sg + gap / 2 + seg;
      }
    } else if (p.v > 0.02) {
      const v = Math.min(p.v, 0.999);
      tipA = -Math.PI / 2 + 2 * Math.PI * v;
      span = 2 * Math.PI * v;
    }
  }
  if (tipA !== null) {
    const L = Math.min(0.2, span);
    const sw = ((Math.min(span, 0.45) * 180) / Math.PI).toFixed(1);
    return (
      `<g class="tip" style="stroke:var(--text)"><path d="${ap(rr, tipA - L, tipA)}"${frozen ? ` opacity=".7"` : ` opacity="0"`}>` +
      (frozen ? "" : `<animate attributeName="opacity" values="0;.95;0" dur="1.6s" repeatCount="indefinite"/>`) +
      `</path>` +
      (frozen ? "" : `<animateTransform attributeName="transform" type="rotate" from="${-sw} 0 0" to="0 0 0" dur="1.6s" repeatCount="indefinite"/>`) +
      `</g>`
    );
  }
  return (
    `<g><path class="wip" d="${ap(rr, -Math.PI / 2, -Math.PI / 2 + Math.PI / 3)}" style="stroke:${col}"/>` +
    (frozen ? "" : `<animateTransform attributeName="transform" type="rotate" from="0 0 0" to="360 0 0" dur="2s" repeatCount="indefinite"/>`) +
    `</g>`
  );
}

function rippleSvg(n: SNode): string {
  if (!n.wait) return "";
  return `<circle class="rip" r="${n.r + 3}"><animate attributeName="r" from="${n.r + 3}" to="${n.r + 12}" dur="2.4s" repeatCount="indefinite"/><animate attributeName="opacity" from=".75" to="0" dur="2.4s" repeatCount="indefinite"/></circle>`;
}

/** Label baseline from the node's real extent: circle + completeness arc (fix ticks included) + ripple (r+12) allowance. */
export const labelY = (n: SNode): number => n.r + 17 + (n.prog || n.busy || n.fixd ? 5 : 0) + (n.wait ? 7 : 0);

function nodeParts(n: SNode): Record<string, string> {
  const ly = labelY(n);
  const lab = trunc(n.label, 18);
  const gx =
    n.go || n.ans
      ? `<text class="gx" x="${n.label ? Math.ceil(3.7 * lab.length * (n.big ? 1.1 : 1)) + 8 : n.r + 8}" y="${n.label ? ly : 5}">›</text>`
      : "";
  return {
    rip: rippleSvg(n),
    arc: arcSvg(n),
    wip: wipSvg(n),
    body:
      `<circle class="c" r="${n.r}"/>` +
      (n.glyph
        ? `<text class="gl" dy="${n.gs ? (n.gs * 0.36).toFixed(1) : n.big ? 6 : 4}"${n.gs ? ` style="font-size:${n.gs}px"` : ""}>${esc(n.glyph)}</text>`
        : ""),
    txt:
      n.tx != null
        ? n.tx
        : `${n.label ? `<text class="lb" y="${ly}">${esc(lab)}</text>` : ""}${n.sub ? `<text class="sb" y="${ly + 14}">${esc(n.sub)}</text>` : ""}${gx}`,
  };
}

export class Engine {
  private svg: SVGSVGElement;
  private wrap: HTMLElement;
  private gN: SVGGElement;
  private gE: SVGGElement;
  private gH: SVGGElement;
  private gd: SVGDefsElement;
  private older: HTMLElement | null;
  private hint: HTMLElement | null;
  private live = new Map<string, Live>();
  private edgeEls = new Map<string, EdgeEl>();
  private gradSeq = 0;
  private scene: Scene = { nodes: [], edges: [] };
  private sceneBB: [number, number, number, number] | null = null;
  private vb: number[] | null = null;
  private vbT: number[] | null = null;
  private pan: [number, number] = [0, 0];
  private curS = 1;
  private overflow: [boolean, boolean] = [false, false];
  private userPan = false;
  private zf = 1;
  private baseS = 1;
  private hoverKey: string | null = null;
  private hoverN: SNode | null = null;
  private raf = 0;
  private clock = () => Date.now();
  private pausedAt = 0;
  private pausedTotal = 0;
  private level = 0;
  private navT = 0;
  private transA: Animation[] = [];
  private transG: Element[] = [];
  private wLock = false;
  private wLast = 0;
  private wLockT = 0;
  private zSettle = 0;
  private drag: { x: number; y: number } | null = null;
  private pending = new Set<string>();
  private disposers: (() => void)[] = [];

  constructor(
    host: HTMLElement,
    private h: EngineHandlers,
  ) {
    this.wrap = host;
    this.svg = host.querySelector("svg") as SVGSVGElement;
    this.gd = this.svg.querySelector("defs") as SVGDefsElement;
    this.gH = this.svg.querySelector("#gH") as SVGGElement;
    this.gE = this.svg.querySelector("#gE") as SVGGElement;
    this.gN = this.svg.querySelector("#gN") as SVGGElement;
    this.older = host.querySelector("[data-older]");
    this.hint = host.querySelector("[data-hint]");
    this.bind();
    this.raf = requestAnimationFrame(this.frame);
  }

  private vnow = () => (this.pausedAt || this.clock()) - this.pausedTotal;

  setPaused(p: boolean) {
    if (p && !this.pausedAt) {
      this.pausedAt = this.clock();
      this.svg.pauseAnimations?.();
    } else if (!p && this.pausedAt) {
      this.pausedTotal += this.clock() - this.pausedAt;
      this.pausedAt = 0;
      this.svg.unpauseAnimations?.();
    }
  }

  /** The depth of the current level; a wheel past the bottom goes up only while there is a level above. */
  setLevel(n: number) {
    this.level = n;
  }

  /** Fire the comet on every link/path whose event key is in `keys` (one real event each). */
  fire(keys: readonly string[]) {
    keys.forEach((k) => this.pending.add(k));
  }

  hovered(): SNode | null {
    return this.hoverN;
  }

  /** Draws `sc`. `snap` = no tween (arrival on a level); false = the live update that keeps nodes moving. */
  setScene(sc: Scene, snap: boolean) {
    this.scene = sc;
    const keys = new Set(sc.nodes.map((n) => n.key));
    sc.nodes.forEach((n) => {
      let L = this.live.get(n.key);
      if (!L) {
        const el = mk("g");
        el.dataset.key = n.key;
        const slots: Record<string, SVGGElement> = {};
        ["rip", "arc", "wip", "body", "txt"].forEach((k) => {
          const g = mk("g");
          el.appendChild(g);
          slots[k] = g;
        });
        const ti = mk("title");
        el.appendChild(ti);
        this.gN.appendChild(el);
        L = { el, x: n.x, y: n.y, s: snap ? 1 : 0, tx: n.x, ty: n.y, sig: {}, slots, ti, dying: false, n };
        this.live.set(n.key, L);
      }
      L.dying = false;
      L.tx = n.x;
      L.ty = n.y;
      L.n = n;
      if (sc.metro) {
        L.x = n.x;
        L.y = n.y;
        L.s = 1;
      }
      const cls = `nd t-${n.hue} ${n.style || ""} ${n.big ? "big" : ""} ${n.go || n.ans || n.unfold ? "click" : ""} ${n.sel ? "sel" : ""}`;
      if (L.cls !== cls) {
        L.el.setAttribute("class", cls);
        L.cls = cls;
      }
      L.el.style.opacity = n.op != null && n.op < 1 ? String(n.op) : "";
      const parts = nodeParts(n);
      for (const k in parts) {
        if (L.sig[k] !== parts[k]) {
          L.slots[k].innerHTML = parts[k];
          L.sig[k] = parts[k];
        }
      }
      const tt = n.title || n.label || "";
      if (L.tt !== tt) {
        L.ti.textContent = tt;
        L.tt = tt;
      }
    });
    this.live.forEach((L, k) => {
      if (!keys.has(k)) L.dying = true;
    });
    const ekeys = new Set(sc.edges.map((e) => e.key).concat((sc.paths || []).map((p) => p.key)));
    (sc.paths || []).forEach((p) => {
      let E = this.edgeEls.get(p.key);
      if (!E) {
        const el = mk("g");
        el.innerHTML = `<path class="core e"/><path class="fl glow" filter="url(#cmtblur)"/><path class="fl crisp"/><title></title>`;
        const [core, gl, cr, ti] = Array.from(el.children) as [SVGElement, SVGElement, SVGElement, SVGTitleElement];
        this.gE.appendChild(el);
        const gid = "lg" + ++this.gradSeq;
        const gr = mk("linearGradient");
        gr.setAttribute("id", gid);
        gr.setAttribute("gradientUnits", "userSpaceOnUse");
        this.gd.appendChild(gr);
        E = { el, core, gl, cr, ti, gid, gr, P: true };
        this.edgeEls.set(p.key, E);
      }
      E.o = p.op ?? 1;
      E.el.setAttribute("class", "eg");
      E.el.style.display = "";
      const d = rpath(p.pts, BEND);
      if (E.d !== d) {
        E.d = d;
        [E.core, E.gl, E.cr].forEach((e) => e.setAttribute("d", d));
        E.len = (E.core as unknown as SVGPathElement).getTotalLength?.() ?? 0;
      }
      const col = p.color || "var(--border-field)";
      const x1 = p.pts[0][0];
      const x2 = p.pts[p.pts.length - 1][0];
      const Ln = Math.max(1, x2 - x1);
      const k = Math.min(0.45, 26 / Ln);
      const fm = (v: number) => v.toFixed(2);
      if (p.fs || p.fe) {
        E.gr.setAttribute("x1", x1.toFixed(1));
        E.gr.setAttribute("x2", x2.toFixed(1));
        E.gr.setAttribute("y1", "0");
        E.gr.setAttribute("y2", "0");
        E.gr.innerHTML =
          (p.fs
            ? `<stop offset="0" style="stop-color:${col}" stop-opacity=".1"/><stop offset="${fm(k)}" style="stop-color:${col}"/>`
            : `<stop offset="0" style="stop-color:${col}"/>`) +
          (p.fe
            ? `<stop offset="${fm(1 - k)}" style="stop-color:${col}"/><stop offset="1" style="stop-color:${col}" stop-opacity=".1"/>`
            : `<stop offset="1" style="stop-color:${col}"/>`);
        E.core.style.stroke = `url(#${E.gid})`;
      } else E.core.style.stroke = col;
      E.core.style.strokeWidth = "2.2px";
      E.core.style.strokeLinecap = "round";
      E.core.style.strokeLinejoin = "round";
      E.core.style.strokeDasharray = p.dash ? "4 5" : "";
      E.ti.textContent = p.title || "";
      const evk = Array.isArray(p.evk) ? p.evk : p.evk ? [p.evk] : [];
      if (!snap && evk.some((k2) => this.pending.has(k2))) E.t0 = this.vnow();
    });
    sc.edges.forEach((e) => {
      let E = this.edgeEls.get(e.key);
      if (!E) {
        const el = mk("g");
        el.innerHTML = `<line class="core"/><line class="fl glow" filter="url(#cmtblur)"/><line class="fl crisp"/><title></title>`;
        const [core, gl, cr, ti] = Array.from(el.children) as [SVGElement, SVGElement, SVGElement, SVGTitleElement];
        this.gE.appendChild(el);
        const gid = "lg" + ++this.gradSeq;
        const gr = mk("linearGradient");
        gr.setAttribute("id", gid);
        gr.setAttribute("gradientUnits", "userSpaceOnUse");
        gr.innerHTML = `<stop offset="0" stop-opacity=".1"/><stop offset=".5" stop-opacity="1"/><stop offset="1" stop-opacity=".1"/>`;
        this.gd.appendChild(gr);
        E = { el, core, gl, cr, ti, gid, gr };
        this.edgeEls.set(e.key, E);
      }
      E.a = e.a || null;
      E.pa = e.pa || null;
      E.b = e.b;
      E.o = e.o ?? 1;
      E.flat = /dash|opt/.test(e.cls || "");
      const w = E.flat ? 1.3 : e.thr != null ? 1 + e.thr * 1.1 : 2.2;
      if (e.evk && !E.flat && !snap && this.pending.has(e.evk)) E.t0 = this.vnow();
      E.blocked = !!e.blocked;
      E.base = E.blocked ? "var(--tone-danger-fg)" : "var(--border-field)";
      E.hotc = E.blocked ? "color-mix(in srgb,var(--tone-danger-fg) 70%,var(--text))" : "var(--text-faint)";
      E.el.setAttribute("class", "eg " + (e.cls || "") + (E.flat ? " flat" : ""));
      E.core.setAttribute("class", "core e " + (E.flat ? e.cls || "" : ""));
      E.core.style.strokeWidth = w + "px";
      E.core.style.display = e.eph ? "none" : "";
      E.ti.textContent = e.title || "";
      if (E.flat) E.core.style.stroke = "";
      E.curc = null;
    });
    this.edgeEls.forEach((E, k) => {
      if (!ekeys.has(k)) {
        E.el.remove();
        E.gr.remove();
        this.edgeEls.delete(k);
      }
    });
    this.pending.clear();
    this.gH.innerHTML =
      (sc.raw || "") +
      (sc.rules || []).map((r) => `<line class="rule" x1="${r.x1}" y1="${r.y}" x2="${r.x2}" y2="${r.y}"/>`).join("") +
      (sc.heads || []).map((hd) => `<text class="hd ${hd.l ? "l" : ""}" x="${hd.x}" y="${hd.y}">${esc(hd.t)}</text>`).join("");
    if (sc.nodes.length) {
      let x0 = Infinity;
      let x1 = -Infinity;
      let y0 = Infinity;
      let y1 = -Infinity;
      sc.nodes.forEach((n) => {
        const mw = Math.max(34, 3.9 * Math.max(trunc(n.label, 18).length, (n.sub || "").length));
        x0 = Math.min(x0, n.x - n.r - (n.label ? mw : 8));
        x1 = Math.max(x1, n.x + n.r + (n.label ? mw : 8));
        y0 = Math.min(y0, n.y - n.r - (n.wait ? 16 : 10));
        y1 = Math.max(y1, n.y + (n.label || n.sub ? labelY(n) + (n.sub ? 18 : 6) : n.r + 10));
      });
      (sc.heads || []).forEach((hd) => {
        x0 = Math.min(x0, hd.x - (hd.l ? 100 : 60));
        x1 = Math.max(x1, hd.x + (hd.l ? 6 : 60));
        y0 = Math.min(y0, hd.y - 18);
        y1 = Math.max(y1, hd.y + 6);
      });
      (sc.rules || []).forEach((r) => {
        x0 = Math.min(x0, r.x1);
        x1 = Math.max(x1, r.x2);
      });
      this.sceneBB = [x0 - 24, y0 - 24, x1 + 24, y1 + 24];
    } else this.sceneBB = [-410, -210, 410, 210];
    if (sc.bb) this.sceneBB = sc.bb;
    this.refit(snap || !this.vb);
  }

  /** Arrival on a new level: drop the old scene's elements and reset the camera. */
  clear() {
    this.live.forEach((L) => L.el.remove());
    this.live.clear();
    this.edgeEls.forEach((E) => {
      E.el.remove();
      E.gr.remove();
    });
    this.edgeEls.clear();
    this.hoverKey = null;
    this.hoverN = null;
    this.pan = [0, 0];
    this.userPan = false;
    this.zf = 1;
    this.navT = performance.now();
  }

  private refit(snap: boolean) {
    if (!this.sceneBB) return;
    const cw = this.svg.clientWidth || 900;
    const ch = this.svg.clientHeight || 560;
    const [x0, y0, x1, y1] = this.sceneBB;
    const bw = x1 - x0;
    const bh = y1 - y0;
    this.baseS = fitScale(cw, ch, bw, bh);
    // Zooming out (zf < 1) is only the gesture that goes up a level: the drawing itself does not shrink.
    const sc = this.baseS * Math.max(this.zf, 1);
    this.curS = sc;
    const w = cw / sc;
    const h = ch / sc;
    this.overflow = [bw > w + 1, bh > h + 1];
    if (this.overflow[0] && !this.userPan) {
      // "now" is always in view: a map wider than the viewport anchors on the right edge
      this.pan[0] = this.scene.metro ? bw - w : this.scene.focusX != null ? this.scene.focusX + (this.scene.focusPad ?? 0) - w - x0 : this.pan[0];
    }
    this.pan[0] = this.overflow[0] ? Math.max(0, Math.min(this.pan[0], bw - w)) : 0;
    this.pan[1] = this.overflow[1] ? Math.max(0, Math.min(this.pan[1], bh - h)) : 0;
    this.updOlder(this.scene.metro && this.overflow[0] && this.pan[0] > 2 ? x0 + this.pan[0] : null);
    const vx = this.overflow[0] ? x0 + this.pan[0] : (x0 + x1) / 2 - w / 2;
    const vy = this.overflow[1] ? y0 + this.pan[1] : (y0 + y1) / 2 - h / 2;
    this.vbT = [vx, vy, w, h];
    if (snap || !this.vb) this.vb = this.vbT.slice();
    this.updHint();
  }

  private updOlder(leftX: number | null) {
    const el = this.older;
    if (!el) return;
    if (leftX == null || !this.scene.warpX) {
      el.style.display = "none";
      return;
    }
    let lo = 0;
    let hi = 1e7;
    for (let i = 0; i < 60; i++) {
      const m = (lo + hi) / 2;
      if (this.scene.warpX(m) > leftX) lo = m;
      else hi = m;
    }
    el.style.display = "block";
    el.title = "older: " + ageS(Math.max(lo, 0) * 60e3) + " hidden to the left — drag to pan";
  }

  private updHint() {
    const hn = this.hint;
    if (!hn) return;
    const ov = this.overflow[0] || this.overflow[1];
    const cl = this.scene.nodes.some((n) => n.go || n.ans || n.unfold);
    hn.title = [cl ? "click or zoom a circle to go in" : "", "Esc or double-click to go up", ov ? "drag to pan" : ""].filter(Boolean).join(" · ");
    hn.style.display = cl || ov ? "" : "none";
  }

  private frame = () => {
    const k = 0.14;
    this.live.forEach((L, key) => {
      L.x += (L.tx - L.x) * k;
      L.y += (L.ty - L.y) * k;
      L.s += ((L.dying ? 0 : 1) - L.s) * k;
      if (L.dying && L.s < 0.04) {
        L.el.remove();
        this.live.delete(key);
        return;
      }
      L.el.setAttribute("transform", `translate(${L.x.toFixed(1)},${L.y.toFixed(1)}) scale(${L.s.toFixed(3)})`);
    });
    this.edgeEls.forEach((E) => {
      if (E.P) {
        const ph = E.t0 ? (this.vnow() - E.t0) / PULSE_MS : 2;
        const on = ph >= 0 && ph < 1;
        E.gl.style.display = E.cr.style.display = on ? "" : "none";
        if (on) {
          const Le = Math.max(1, E.len || 1);
          const da = `12 ${(Le + 40).toFixed(1)}`;
          const dof = (12 - ph * (Le + 12)).toFixed(1);
          for (const ln of [E.gl, E.cr]) {
            ln.setAttribute("stroke-dasharray", da);
            ln.setAttribute("stroke-dashoffset", dof);
          }
        }
        E.el.style.opacity = (E.o ?? 1).toFixed(2);
        return;
      }
      const a = E.a ? this.live.get(E.a) : E.pa ? { x: E.pa.x, y: E.pa.y, s: 1, n: { r: 0, prog: null, busy: false } } : null;
      const b = E.b ? this.live.get(E.b) : null;
      if (!a || !b) {
        E.el.style.display = "none";
        return;
      }
      E.el.style.display = "";
      const an = a.n as { r: number; prog?: unknown; busy?: boolean };
      const dx = b.x - a.x;
      const dy = b.y - a.y;
      const L = Math.hypot(dx, dy) || 1;
      const ra = an.r * a.s + 3 + (an.prog || an.busy ? 6 * a.s : 0);
      const rb = b.n.r * b.s + 3 + (b.n.prog || b.n.busy ? 6 * b.s : 0);
      const X1 = (a.x + (dx / L) * ra).toFixed(1);
      const Y1 = (a.y + (dy / L) * ra).toFixed(1);
      const x2 = b.x - (dx / L) * rb;
      const y2 = b.y - (dy / L) * rb;
      const X2 = x2.toFixed(1);
      const Y2 = y2.toFixed(1);
      if (!E.flat) {
        E.gr.setAttribute("x1", X1);
        E.gr.setAttribute("y1", Y1);
        E.gr.setAttribute("x2", X2);
        E.gr.setAttribute("y2", Y2);
      }
      for (const ln of [E.core, E.gl, E.cr]) {
        ln.setAttribute("x1", X1);
        ln.setAttribute("y1", Y1);
        ln.setAttribute("x2", X2);
        ln.setAttribute("y2", Y2);
      }
      const ph = E.t0 ? (this.vnow() - E.t0) / PULSE_MS : 2;
      const on = ph >= 0 && ph < 1;
      E.gl.style.display = E.cr.style.display = on ? "" : "none";
      if (on) {
        const Le = Math.max(1, Math.hypot(x2 - (a.x + (dx / L) * ra), y2 - (a.y + (dy / L) * ra)));
        const da = `12 ${(Le + 40).toFixed(1)}`;
        const dof = (12 - ph * (Le + 12)).toFixed(1);
        for (const ln of [E.gl, E.cr]) {
          ln.setAttribute("stroke-dasharray", da);
          ln.setAttribute("stroke-dashoffset", dof);
        }
      }
      if (!E.flat) {
        const hot = this.hoverKey && (E.a === this.hoverKey || E.b === this.hoverKey);
        const c = hot ? E.hotc : E.base;
        if (E.curc !== c) {
          E.core.style.stroke = `url(#${E.gid})`;
          E.gr.querySelectorAll<SVGStopElement>("stop").forEach((st) => st.setAttribute("style", `stop-color:${c}`));
          E.curc = c as string;
        }
      }
      E.el.style.opacity = (Math.min(a.s, b.s) * (E.o ?? 1)).toFixed(2);
    });
    if (this.vb && this.vbT) {
      for (let i = 0; i < 4; i++) this.vb[i] += (this.vbT[i] - this.vb[i]) * 0.1;
      this.svg.setAttribute("viewBox", this.vb.map((v) => v.toFixed(1)).join(" "));
    }
    this.raf = requestAnimationFrame(this.frame);
  };

  // ---- camera transition: the child layer grows out of its node, or shrinks back into it -------------------
  private scr(L: Live) {
    const r = this.wrap.getBoundingClientRect();
    const vb = this.vb as number[];
    return { x: ((L.x - vb[0]) * r.width) / vb[2], y: ((L.y - vb[1]) * r.height) / vb[3], r: Math.max(6, ((L.n.r || 10) * L.s * r.width) / vb[2]) };
  }

  /** The screen position of the node a `go` leads to, for the transition origin. */
  nodeScreen(go: string[] | null, key?: string | null) {
    let hit: Live | null = null;
    this.live.forEach((L, k) => {
      if (!hit && !L.dying && (key ? k === key : !!go && !!L.n.go && L.n.go.join("/") === go.join("/"))) hit = L;
    });
    return hit ? this.scr(hit) : null;
  }

  /** Clone the old frame as a ghost to animate away while the new level animates in. Call before `clear()`. */
  ghost(): SVGSVGElement {
    const g = this.svg.cloneNode(true) as SVGSVGElement;
    g.removeAttribute("id");
    g.style.cssText = "position:absolute;left:0;top:0;width:100%;height:100%;pointer-events:none";
    this.svg.after(g);
    return g;
  }

  transition(ghost: SVGSVGElement, mode: "in" | "out", a: { x: number; y: number; r: number } | null) {
    this.endTrans(ghost);
    // No Web Animations (a bare DOM): the level just switches.
    if (typeof this.svg.animate !== "function") return ghost.remove();
    const r = this.wrap.getBoundingClientRect();
    const D = 300;
    const ease = "cubic-bezier(.2,.7,.2,1)";
    const o = a || { x: r.width / 2, y: r.height / 2, r: 20 };
    const k = Math.max(0.05, Math.min(0.3, (2 * o.r) / Math.min(r.width, r.height)));
    const org = o.x.toFixed(0) + "px " + o.y.toFixed(0) + "px";
    this.svg.style.transformOrigin = ghost.style.transformOrigin = org;
    const opt = { duration: D, easing: ease };
    const A =
      mode === "in"
        ? [
            this.svg.animate([{ transform: "scale(" + k + ")", opacity: 0 }, { transform: "scale(1)", opacity: 1 }], opt),
            ghost.animate([{ transform: "scale(1)", opacity: 1 }, { opacity: 0, offset: 0.7 }, { transform: "scale(5)", opacity: 0 }], opt),
          ]
        : [
            this.svg.animate([{ transform: "scale(3)", opacity: 0 }, { transform: "scale(1)", opacity: 1 }], opt),
            ghost.animate([{ transform: "scale(1)", opacity: 1 }, { opacity: 0, offset: 0.7 }, { transform: "scale(" + k + ")", opacity: 0 }], opt),
          ];
    this.transA = A;
    this.transG = [ghost];
    A[1].onfinish = () => {
      ghost.remove();
      this.svg.style.transformOrigin = "";
    };
  }

  /** Cancels a running transition (and the previous ghost) before a new one starts. */
  endTrans(keep?: Element) {
    this.transA.forEach((a) => {
      a.onfinish = null;
      a.cancel();
    });
    this.transG.forEach((g) => g !== keep && g.remove());
    this.transA = [];
    this.transG = [];
    this.svg.style.transformOrigin = "";
  }

  // ---- input -----------------------------------------------------------------------------------------------
  private pickNode(mx: number, my: number): Live | null {
    let best: Live | null = null;
    let bd = 70;
    this.live.forEach((L) => {
      if (L.dying || !L.n.go) return;
      const q = this.scr(L);
      const d = Math.hypot(q.x - mx, q.y - my) - q.r;
      if (d < bd) {
        bd = d;
        best = L;
      }
    });
    return best;
  }

  private bind() {
    const on = <T extends EventTarget>(t: T, ev: string, fn: (e: never) => void, opt?: AddEventListenerOptions) => {
      t.addEventListener(ev, fn as EventListener, opt);
      this.disposers.push(() => t.removeEventListener(ev, fn as EventListener, opt));
    };
    on(this.gN, "click", (ev: MouseEvent) => {
      const g = (ev.target as Element).closest("g[data-key]") as SVGGElement | null;
      if (!g) return;
      const L = this.live.get(g.dataset.key as string);
      if (!L) return;
      const n = L.n;
      if (n.ans) this.h.onAnswer(n.ans);
      else if (n.go) this.h.onGo(n.go, g.dataset.key as string);
      else if (n.unfold) this.h.onUnfold();
    });
    on(this.gN, "mouseover", (ev: MouseEvent) => {
      const g = (ev.target as Element).closest("g[data-key]") as SVGGElement | null;
      const L = g && this.live.get(g.dataset.key as string);
      if (L && L.n !== this.hoverN) {
        this.hoverN = L.n;
        this.hoverKey = (g as SVGGElement).dataset.key as string;
        this.h.onHover(L.n);
      }
    });
    on(this.gN, "mouseleave", () => {
      this.hoverN = null;
      this.hoverKey = null;
      this.h.onHover(null);
    });
    on(
      this.wrap,
      "wheel",
      (ev: WheelEvent) => {
        ev.preventDefault();
        const t = performance.now();
        const r = this.wrap.getBoundingClientRect();
        if (this.wLock) {
          const quiet = t - this.wLast > 160 && t > this.wLockT;
          this.wLast = t;
          if (!quiet) return;
          this.wLock = false;
        }
        this.wLast = t;
        if (ev.shiftKey || Math.abs(ev.deltaX) > Math.abs(ev.deltaY)) {
          this.userPan = true;
          this.pan[0] += (ev.deltaX || ev.deltaY) / this.curS;
          this.refit(false);
          return;
        }
        const mx = ev.clientX - r.left;
        const my = ev.clientY - r.top;
        const base = this.baseS;
        let nz = Math.min(this.zf * Math.exp(-ev.deltaY * (ev.deltaMode === 1 ? 16 : 1) * (ev.ctrlKey ? 0.01 : 0.0016)), 4);
        const lock = () => {
          this.wLock = true;
          this.wLockT = t + 350;
        };
        if (nz < ZOUT) {
          if (this.level > 0) {
            lock();
            this.h.onUp();
            return;
          }
          nz = ZOUT;
        }
        if (nz >= ZIN) {
          const L = this.pickNode(mx, my);
          if (L) {
            lock();
            this.h.onGo(L.n.go as string[], L.n.key);
            return;
          }
          nz = Math.min(nz, ZFREE);
        }
        const [vx, vy, vw, vh] = this.vbT as number[];
        const bb = this.sceneBB as number[];
        const wx = vx + (mx / r.width) * vw;
        const wy = vy + (my / r.height) * vh;
        const w2 = r.width / (base * Math.max(nz, 1));
        const h2 = r.height / (base * Math.max(nz, 1));
        this.zf = nz;
        this.userPan = true;
        this.pan[0] = wx - (mx / r.width) * w2 - bb[0];
        this.pan[1] = wy - (my / r.height) * h2 - bb[1];
        this.refit(false);
        clearTimeout(this.zSettle);
        this.zSettle = window.setTimeout(() => {
          if (this.zf < 1) {
            this.zf = 1;
            this.refit(false);
          }
        }, 450);
      },
      { passive: false },
    );
    on(this.wrap, "dblclick", (ev: MouseEvent) => {
      if (!this.level || (ev.target as Element).closest("g[data-key],[data-older],[data-hint]") || performance.now() - this.navT < 600) return;
      this.h.onUp();
    });
    on(this.wrap, "pointerdown", (ev: PointerEvent) => {
      if ((ev.target as Element).closest("g[data-key]")) return;
      this.drag = { x: ev.clientX, y: ev.clientY };
    });
    on(window, "pointermove", (ev: PointerEvent) => {
      if (!this.drag) return;
      this.userPan = true;
      this.pan[0] -= (ev.clientX - this.drag.x) / this.curS;
      this.pan[1] -= (ev.clientY - this.drag.y) / this.curS;
      this.drag = { x: ev.clientX, y: ev.clientY };
      this.refit(false);
    });
    on(window, "pointerup", () => {
      this.drag = null;
    });
    on(window, "resize", () => this.refit(true));
    if (this.older) on(this.older, "click", () => {
      this.userPan = true;
      this.pan[0] -= 300 / this.curS;
      this.refit(false);
    });
  }

  dispose() {
    cancelAnimationFrame(this.raf);
    clearTimeout(this.zSettle);
    this.endTrans();
    this.disposers.forEach((d) => d());
  }
}
