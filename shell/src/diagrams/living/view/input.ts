// Pointer and keyboard.
import type { LivingRoute } from "../types";
import { clamp } from "./base";
import type { MetroHit } from "./metro";
import { describe, describeMetro, hit, hitMetro, type Tip } from "./pointer";
import type { Engine } from "./state";
import { setHover } from "./updates";

export interface Actions {
  navigate: (route: LivingRoute) => void;
  back: () => void;
}

const typing = (t: EventTarget | null) => t instanceof HTMLElement && (t.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(t.tagName));

export function openable(e: Engine, h: MetroHit | null) {
  return !!h && (h.lane === "fold" || (e.M!.model.level === "project" ? h.lane.startsWith("t:") : e.M!.model.level === "tree"));
}

function showTip(e: Engine, el: HTMLElement, lines: Tip | null, x = 0, y = 0) {
  el.style.display = lines ? "block" : "none";
  if (!lines) return;
  const title = document.createElement("b");
  title.textContent = lines[0];
  const body = document.createElement("span");
  body.textContent = lines[1];
  el.replaceChildren(title, body);
  const w = el.offsetWidth;
  const h = el.offsetHeight;
  el.style.left = clamp(x + 14, 4, e.W - w - 4) + "px";
  el.style.top = Math.max(4, y + 18 + h > e.H ? y - h - 12 : y + 18) + "px";
}

export function attachInput(e: Engine, host: HTMLElement, canvas: HTMLCanvasElement, tip: HTMLElement, actions: Actions) {
  const off = new AbortController();
  const { signal } = off;
  const at = (ev: MouseEvent): [number, number] => {
    const box = host.getBoundingClientRect();
    return [ev.clientX - box.left, ev.clientY - box.top];
  };

  canvas.addEventListener("pointermove", (ev) => {
    if (e.trans) return;
    const [x, y] = at(ev);
    if (e.view.project) {
      e.mhover = hitMetro(e.M, x, y);
      canvas.style.cursor = openable(e, e.mhover) ? "pointer" : "";
      showTip(e, tip, e.mhover ? describeMetro(e.M!, e.mhover) : null, x, y);
      return;
    }
    const id = hit(e, x, y);
    if (id !== e.hover) setHover(e, id);
    canvas.style.cursor = id ? "pointer" : "";
    showTip(e, tip, id ? describe(e, e.L!.by.get(id)!) : null, x, y);
  }, { signal });

  canvas.addEventListener("pointerleave", () => {
    setHover(e, null);
    e.mhover = null;
    showTip(e, tip, null);
  }, { signal });

  canvas.addEventListener("click", (ev) => {
    const a = e.view;
    if (e.trans || !e.L) return;
    const [x, y] = at(ev);
    if (a.project) {
      const h = hitMetro(e.M, x, y);
      if (!h || !openable(e, h)) return;
      if (h.lane === "fold") return actions.navigate({ ...a, page: e.M!.fold!.next || undefined });
      if (e.M!.model.level === "project") return actions.navigate({ project: a.project, tree: h.lane.slice(2), range: a.range });
      const l = e.M!.lanes.find((q) => q.key === h.lane)!;
      return actions.navigate({ project: a.project, tree: a.tree, branch: l.trunk ? "root" : l.kid, range: a.range });
    }
    const id = hit(e, x, y);
    if (!id) return;
    const m = e.L.by.get(id)!;
    if (m.level === "daemon" || m.level === "idle" || !m.pk) return;
    actions.navigate({ project: m.pk, tree: m.tid, branch: m.level === "branch" ? m.bid : undefined });
  }, { signal });

  window.addEventListener("keydown", (ev) => {
    if (ev.key !== "Escape" || ev.defaultPrevented || ev.ctrlKey || ev.metaKey || ev.altKey || typing(ev.target) || document.hidden) return;
    /* nothing to leave: the key is someone else's */
    if (!e.view.project) return;
    ev.preventDefault();
    actions.back();
  }, { signal });

  return () => off.abort();
}
