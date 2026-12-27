import { useEffect, useRef } from "react";

/**
 * The browser's history as the phone's Back, for the remote build only: `remote/main.tsx` turns it
 * on. Off (the desktop shell, the preview, tests) the router keeps its location in memory and a
 * sheet touches no history.
 *
 * An open sheet owns one extra history entry, a copy of the page under it, so Back closes the sheet
 * instead of leaving the page. Whatever is pushed while it is open (a link in the sheet) buries
 * that entry; being a duplicate of the one below, it is skipped when Back lands on it.
 */
const MARK = "nucleosSheet";

let enabled = false;
let lastId = 0;
const open = new Set<number>();

function markOf(state: unknown): number | undefined {
  const mark = (state as Record<string, unknown> | null)?.[MARK];
  return typeof mark === "number" ? mark : undefined;
}

function skipOrphan(event: PopStateEvent): void {
  const mark = markOf(event.state);
  if (mark !== undefined && !open.has(mark)) window.history.back();
}

export function webHistoryEnabled(): boolean {
  return enabled;
}

export function setWebHistory(value: boolean): void {
  if (value === enabled) return;
  enabled = value;
  if (value) window.addEventListener("popstate", skipOrphan);
  else window.removeEventListener("popstate", skipOrphan);
}

/** While `isOpen`, Back calls `close` rather than navigating. */
export function useBackToClose(isOpen: boolean, close: () => void): void {
  const closeRef = useRef(close);
  useEffect(() => {
    closeRef.current = close;
  });
  useEffect(() => {
    if (!isOpen || !enabled) return undefined;
    const id = ++lastId;
    const state = (window.history.state ?? {}) as Record<string, unknown>;
    const held = markOf(state);
    if (held !== undefined && !open.has(held)) {
      window.history.replaceState({ ...state, [MARK]: id }, "");
    } else {
      // The router counts entries in `__TSR_index`; the copy is one further on.
      const index = typeof state.__TSR_index === "number" ? state.__TSR_index + 1 : undefined;
      window.history.pushState({ ...state, ...(index === undefined ? {} : { __TSR_index: index }), [MARK]: id }, "");
    }
    open.add(id);
    const onPop = (event: PopStateEvent) => {
      if (markOf(event.state) !== id) closeRef.current();
    };
    window.addEventListener("popstate", onPop);
    return () => {
      window.removeEventListener("popstate", onPop);
      open.delete(id);
      // Deferred: a link that closed the sheet writes its own entry first, and then there is
      // nothing of ours on top to take back.
      setTimeout(() => {
        if (markOf(window.history.state) === id) window.history.back();
      }, 0);
    };
  }, [isOpen]);
}
