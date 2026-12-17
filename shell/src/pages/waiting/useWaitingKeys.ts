import { useEffect, useRef, type RefObject } from "react";

export function isTyping(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  return target.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(target.tagName);
}

export interface WaitingKeyActions {
  /** K, or ArrowDown outside the pane. */
  forward: () => void;
  /** J, or ArrowUp outside the pane. */
  back: () => void;
  /** V or Shift+R. */
  review: () => void;
  /** A is 0, D is 1. */
  choose: (index: 0 | 1) => void;
  /** R: the caller opens the box only when the item is `answerable`. */
  answer: () => void;
  skip: () => void;
  /** Esc. */
  escape: () => void;
  /** False leaves ArrowUp/Down to scroll the page: Review moves with K and J only. */
  arrows?: boolean;
}

/**
 * The Waiting page's keys, on `window`. Typing, and any Ctrl/Cmd/Alt chord, mute all of them; a
 * held A, D or S acts once (`e.repeat`), so one long press cannot handle a second item. The
 * answer box takes Ctrl/Cmd+Enter and Esc itself, because typing mutes this handler.
 */
export function useWaitingKeys(actions: WaitingKeyActions, paneRef: RefObject<HTMLElement | null>): void {
  const latest = useRef(actions);
  latest.current = actions;

  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.ctrlKey || e.metaKey || e.altKey || isTyping(e.target)) return;
      const a = latest.current;
      const k = e.key.toLowerCase();
      const arrows = a.arrows !== false && !(e.target instanceof Node && paneRef.current?.contains(e.target));
      if (k === "v" || (k === "r" && e.shiftKey)) a.review();
      else if (k === "r") a.answer();
      else if ((k === "a" || k === "d") && !e.shiftKey) {
        if (e.repeat) return;
        e.preventDefault();
        a.choose(k === "a" ? 0 : 1);
      } else if (k === "s" && !e.shiftKey) {
        if (e.repeat) return;
        a.skip();
      } else if (k === "escape") a.escape();
      else if (k === "k" || (arrows && e.key === "ArrowDown")) {
        e.preventDefault();
        a.forward();
      } else if (k === "j" || (arrows && e.key === "ArrowUp")) {
        e.preventDefault();
        a.back();
      } else if (k === "enter" && e.target instanceof HTMLElement && e.target.closest(".wp-list .wp-row")) {
        paneRef.current?.focus();
      }
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [paneRef]);
}
