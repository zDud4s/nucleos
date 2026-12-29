// One living logo on one element: the frame loop and everything that has to be undone again.
import type { LivingFeed, LivingRoute } from "../types";
import { clamp } from "./base";
import { chromeOf, freshness, normalRoute, sameRoute, up, type Chrome } from "./chrome";
import { attachInput } from "./input";
import { layoutMetro } from "./metroLayout";
import { drawMorph } from "./morph";
import { settle } from "./motion";
import { drawMetro } from "./paintMetro";
import { runningSet } from "./pulses";
import { drawRadial } from "./radial";
import { Engine } from "./state";
import { takeFeed, takeRoute, takeSize } from "./updates";

export interface LivingEngine {
  setFeed(feed: LivingFeed): void;
  setRoute(route: LivingRoute): void;
  destroy(): void;
  /** For tests and measurements. */
  readonly state: Engine;
}

export interface LivingHost {
  host: HTMLElement;
  canvas: HTMLCanvasElement;
  tip: HTMLElement;
  onNavigate: (route: LivingRoute) => void;
  onChrome: (chrome: Chrome) => void;
}

function frame(e: Engine, now: number, dt: number) {
  e.ctx.setTransform(e.DPR, 0, 0, e.DPR, 0, 0);
  e.ctx.clearRect(0, 0, e.W, e.H);
  if (!e.L) return;
  settle(e, dt);
  if (e.view.project && !e.stale) e.M = layoutMetro(e);
  if (e.trans) return drawMorph(e, now);
  if (e.view.project) {
    e.pulses = [];
    drawMetro(e, now, 1, true);
  } else drawRadial(e, now, 1);
}

export function createLiving({ host, canvas, tip, onNavigate, onChrome }: LivingHost): LivingEngine {
  const query = window.matchMedia?.("(prefers-reduced-motion: reduce)");
  const e = new Engine(canvas.getContext("2d")!, query ?? { matches: false });

  let chromeSig = "";
  const publish = () => {
    const chrome = chromeOf(e);
    const sig = JSON.stringify(chrome);
    if (sig === chromeSig) return;
    chromeSig = sig;
    onChrome(chrome);
  };

  /* the bitmap and its box are set together, in pixels: the logo is never stretched, not even while resizing */
  const resize = () => {
    const W = host.clientWidth;
    const H = host.clientHeight;
    const DPR = window.devicePixelRatio || 1;
    if (!W || !H) return;
    canvas.width = Math.round(W * DPR);
    canvas.height = Math.round(H * DPR);
    canvas.style.width = W + "px";
    canvas.style.height = H + "px";
    takeSize(e, W, H, DPR);
    publish();
  };

  let raf = 0;
  let last = 0;
  let destroyed = false;
  const loop = (now: number) => {
    raf = requestAnimationFrame(loop);
    if (!e.W || (window.devicePixelRatio || 1) !== e.DPR) resize();
    if (!e.W) return;
    const dt = clamp((now - last) / 1000 || 0.016, 0, 0.1);
    last = now;
    frame(e, now, dt);
    /* the time window follows the lines being drawn */
    if (e.view.project) publish();
  };
  /* paints only while the page is in front */
  const run = () => {
    if (destroyed || document.hidden) {
      cancelAnimationFrame(raf);
      raf = 0;
    } else if (!raf) raf = requestAnimationFrame(loop);
  };

  let resizeTimer: ReturnType<typeof setTimeout> | undefined;
  const sized =
    typeof ResizeObserver === "undefined"
      ? null
      : new ResizeObserver(() => {
          if (host.clientWidth === e.W && host.clientHeight === e.H) return;
          clearTimeout(resizeTimer);
          if (!e.W) resize();
          else resizeTimer = setTimeout(resize, 120);
        });
  sized?.observe(host);

  const onVisible = () => {
    if (!document.hidden) {
      freshness(e);
      /* what happened while nobody looked does not travel */
      e.running = e.data && !e.partial ? runningSet(e.data) : null;
      e.pulses = [];
      e.quietUntil = performance.now() + 3000;
      publish();
    }
    run();
  };
  document.addEventListener("visibilitychange", onVisible);
  const clock = setInterval(() => {
    if (!document.hidden) publish();
  }, 1000);
  const navigate = (route: LivingRoute) => {
    if (!sameRoute(route, e.view)) onNavigate(normalRoute(route));
  };
  const detach = attachInput(e, host, canvas, tip, { navigate, back: () => navigate(up(e.view)) });

  resize();
  publish();
  run();

  return {
    state: e,
    setFeed(feed) {
      const quiet = e.quietUntil;
      if (document.hidden) e.quietUntil = Infinity;
      takeFeed(e, feed);
      if (document.hidden) e.quietUntil = quiet;
      publish();
    },
    setRoute(route) {
      tip.style.display = "none";
      takeRoute(e, route);
      publish();
    },
    destroy() {
      destroyed = true;
      run();
      clearTimeout(resizeTimer);
      clearInterval(clock);
      sized?.disconnect();
      document.removeEventListener("visibilitychange", onVisible);
      detach();
      e.sprites.dispose();
      canvas.width = canvas.height = 0;
    },
  };
}
