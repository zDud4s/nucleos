import { parseView, type BrainView } from "./item-ref";

const KEY = "brain.view";

function isCoarse(): boolean {
  return typeof window.matchMedia === "function" && window.matchMedia("(pointer: coarse)").matches;
}

/** The last view the owner chose. A convenience, not state: any storage failure reads as "none". */
export function rememberedView(): BrainView | null {
  try {
    const raw = window.localStorage.getItem(KEY);
    const view = raw === null ? null : parseView(raw);
    // The graph is optional on a touch screen: never reopen the page on it.
    if (view === "graph" && isCoarse()) return null;
    return view;
  } catch {
    return null;
  }
}

export function rememberView(view: BrainView): void {
  try {
    window.localStorage.setItem(KEY, view);
  } catch {
    // Private mode or a full quota: the view still switches, it just is not remembered.
  }
}
