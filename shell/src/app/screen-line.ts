import { useEffect, useState } from "react";
import { currentMonitor, getCurrentWindow } from "@tauri-apps/api/window";
import { clampAlong, isVertical, MIDDLE, type NotchEdge } from "./notch-place";

/**
 * The line of the screen the floating quota notch is centred on, in this window's CSS pixels.
 *
 * The floating notch is centred on the monitor's work area (screen minus taskbar; `notch.rs`,
 * `hang`), while the page area starts under the title bar and moves with the window. So this
 * asks Tauri what `hang_along` works from (work area, where this window's content starts, scale)
 * and answers the line `along` of the way down the work area, from the top of this page:
 * `(area top + area height × along - content top) / scale`. `along` is where the owner dragged
 * the notch (`notch-place.ts`). `QuotaNotch` hangs the folded drawing's middle on it (`app.css`,
 * `.quota-notch-contained[data-anchored]`).
 *
 * **The main window's, and never the notch window's.** The floating window holds no capability, so
 * every window API call is refused there — which is why this lives in its own module, imported
 * by `AppShell` alone, and reaches `QuotaNotch` as a prop (`NotchWindow.test.tsx` holds the notch
 * page's files to that).
 *
 * On the top or bottom edge the answer is a column: `along` of the way across the work area,
 * from the left of this page.
 *
 * Asked again whenever the window moves or is resized. `undefined` (notch centred in the window)
 * when there is nothing to ask: outside Tauri or a refused call. Failures are swallowed on
 * purpose; there is nowhere in a notch to report more.
 */
export function useScreenLine(
  enabled: boolean,
  along: number = MIDDLE,
  edge: NotchEdge = "right",
): number | undefined {
  const [geometry, setGeometry] = useState<Geometry | undefined>(undefined);

  useEffect(() => {
    if (!enabled) {
      setGeometry(undefined);
      return;
    }
    let gone = false;
    const stops: (() => void)[] = [];

    const measure = async () => {
      try {
        const own = getCurrentWindow();
        const [monitor, content, scale] = await Promise.all([
          currentMonitor(),
          own.innerPosition(),
          own.scaleFactor(),
        ]);
        if (gone) return;
        if (monitor === null || content === undefined || !(scale > 0)) {
          setGeometry(undefined);
          return;
        }
        const area = monitor.workArea;
        setGeometry({
          top: area.position.y,
          height: area.size.height,
          content: content.y,
          left: area.position.x,
          width: area.size.width,
          contentX: content.x,
          scale,
        });
      } catch {
        if (!gone) setGeometry(undefined);
      }
    };

    const listen = (subscribe: () => Promise<() => void>) => {
      subscribe()
        .then((stop) => (gone ? stop() : stops.push(stop)))
        .catch(() => {});
    };

    void measure();
    try {
      const own = getCurrentWindow();
      listen(() => own.onMoved(() => void measure()));
      listen(() => own.onResized(() => void measure()));
    } catch {
      // Not inside Tauri: nothing moves the window, and the CSS fallback already follows a resize.
    }
    return () => {
      gone = true;
      stops.forEach((stop) => stop());
    };
  }, [enabled]);

  if (geometry === undefined) return undefined;
  const { scale } = geometry;
  // Top or bottom edge: a COLUMN of the screen, the same arithmetic across the work area's width.
  if (!isVertical(edge)) {
    const { left, width, contentX } = geometry;
    return Math.round((left + width * clampAlong(along) - contentX) / scale);
  }
  const { top, height, content } = geometry;
  return Math.round((top + height * clampAlong(along) - content) / scale);
}

/**
 * What the line is worked out from, in physical pixels. Kept instead of the line itself so a drag
 * (which changes only `along`) is arithmetic, not three Tauri calls per frame.
 */
interface Geometry {
  top: number;
  height: number;
  content: number;
  left: number;
  width: number;
  contentX: number;
  scale: number;
}
