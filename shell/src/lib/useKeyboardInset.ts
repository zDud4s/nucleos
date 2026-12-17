import { useEffect } from "react";

/** How much of the layout viewport the on-screen keyboard covers, in px (never negative). */
export function keyboardInset(innerHeight: number, viewport: { height: number; offsetTop: number }): number {
  return Math.max(0, innerHeight - viewport.height - viewport.offsetTop);
}

/**
 * Writes `--kb` on `:root` from `window.visualViewport`. iOS ignores `interactive-widget`, so the
 * keyboard is only visible through the visual viewport. Does nothing where it is missing.
 */
export function useKeyboardInset(): void {
  useEffect(() => {
    const viewport = typeof window === "undefined" ? undefined : window.visualViewport;
    if (viewport === undefined || viewport === null) return undefined;
    const root = document.documentElement;
    const write = () => root.style.setProperty("--kb", `${keyboardInset(window.innerHeight, viewport)}px`);
    write();
    viewport.addEventListener("resize", write);
    viewport.addEventListener("scroll", write);
    return () => {
      viewport.removeEventListener("resize", write);
      viewport.removeEventListener("scroll", write);
      root.style.removeProperty("--kb");
    };
  }, []);
}
