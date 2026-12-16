// §spec diagramas-vivos: semantic zoom. Wheel/pinch around the cursor, drag to pan, and the ways
// back up. It holds only the camera: which layer is shown belongs to the address.
import { useEffect, useLayoutEffect, useRef, useState, type MouseEvent, type PointerEvent, type ReactNode } from "react";

/** Zooming past `ENTER` over a node opens it, past `LEAVE` goes up; the gap keeps it from flapping. */
const ENTER = 1.6;
const LEAVE = 0.7;
const MAX = 1.8;
const MIN = 0.6;
/** A wheel gesture that changed the layer is spent until it pauses this long. */
const GESTURE_GAP_MS = 250;

const HOME = { scale: 1, x: 0, y: 0 };

/** Things that have their own clicks, keys or scrolling. */
const INTERACTIVE = "button, a, input, textarea, select, pre, [role=button], [role=dialog], section[aria-label^='Node '], [data-own]";
const OWN_SCROLL = "pre, [role=dialog], section[aria-label^='Node '], [data-own]";
const TYPING = "input, textarea, select, [contenteditable=true]";

const matches = (target: EventTarget | null, selector: string) =>
  target instanceof Element && target.closest(selector) !== null;

export interface OperationSurfaceProps {
  /** Changes with the layer: the camera goes home and arrives. */
  layerKey: string;
  depth: number;
  onUp: (() => void) | null;
  /** What opens the layer under this element, or null when nothing is beneath it. */
  enterAt: (target: Element) => (() => void) | null;
  children: ReactNode;
}

export function OperationSurface({ layerKey, depth, onUp, enterAt, children }: OperationSurfaceProps) {
  const [camera, setCamera] = useState(HOME);
  const box = useRef<HTMLDivElement>(null);
  const content = useRef<HTMLDivElement>(null);
  const cameraRef = useRef(camera);
  const actions = useRef({ onUp, enterAt });
  const wheel = useRef({ at: 0, spent: false });
  const drag = useRef<{ x: number; y: number } | null>(null);
  const shownDepth = useRef(depth);
  actions.current = { onUp, enterAt };

  const move = (next: typeof HOME) => {
    cameraRef.current = next;
    setCamera(next);
  };

  useLayoutEffect(() => {
    move(HOME);
    const from = depth > shownDepth.current ? 0.92 : depth < shownDepth.current ? 1.08 : null;
    shownDepth.current = depth;
    if (from === null || window.matchMedia?.("(prefers-reduced-motion: reduce)").matches) return;
    content.current?.animate?.([{ transform: `scale(${from})`, opacity: 0.4 }, { transform: "none", opacity: 1 }], {
      duration: 300,
      easing: "ease-out",
    });
  }, [layerKey, depth]);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape" && event.key !== "Backspace") return;
      if (event.defaultPrevented || matches(event.target, TYPING)) return;
      // An open dialog or tooltip takes the key first; a closed `Tip` stays in the DOM, hidden.
      if (document.querySelector("[role=dialog]:not([hidden]), [role=tooltip]:not([hidden])") !== null) return;
      const up = actions.current.onUp;
      if (up === null) return;
      event.preventDefault();
      up();
    };
    // Capture: seen before that popup closes itself on the same key.
    window.addEventListener("keydown", onKey, true);
    return () => window.removeEventListener("keydown", onKey, true);
  }, []);

  // A native listener: React's wheel events are passive and cannot stop the page scrolling.
  useEffect(() => {
    const el = box.current;
    if (el === null) return;
    const onWheel = (event: WheelEvent) => {
      if (matches(event.target, OWN_SCROLL) || Math.abs(event.deltaX) > Math.abs(event.deltaY)) return;
      event.preventDefault();
      const now = Date.now();
      const gesture = wheel.current;
      if (now - gesture.at > GESTURE_GAP_MS) gesture.spent = false;
      gesture.at = now;
      if (gesture.spent) return;
      const from = cameraRef.current;
      const step = event.ctrlKey ? 0.01 : 0.002;
      const scale = Math.min(MAX, Math.max(MIN, from.scale * Math.exp(-event.deltaY * step)));
      if (event.deltaY < 0 && scale >= ENTER && event.target instanceof Element) {
        const enter = actions.current.enterAt(event.target);
        if (enter !== null) {
          gesture.spent = true;
          enter();
          return;
        }
      }
      const up = actions.current.onUp;
      if (event.deltaY > 0 && scale <= LEAVE && up !== null) {
        gesture.spent = true;
        up();
        return;
      }
      // The point under the cursor stays under the cursor.
      const rect = el.getBoundingClientRect();
      const cx = event.clientX - rect.left;
      const cy = event.clientY - rect.top;
      const ratio = scale / from.scale;
      move({ scale, x: cx - (cx - from.x) * ratio, y: cy - (cy - from.y) * ratio });
    };
    el.addEventListener("wheel", onWheel, { passive: false });
    return () => el.removeEventListener("wheel", onWheel);
  }, []);

  const startDrag = (event: PointerEvent) => {
    if (event.button !== 0 || matches(event.target, INTERACTIVE)) return;
    drag.current = { x: event.clientX - cameraRef.current.x, y: event.clientY - cameraRef.current.y };
  };
  const moveDrag = (event: PointerEvent) => {
    if (drag.current === null) return;
    if (event.buttons === 0) {
      drag.current = null;
      return;
    }
    move({ scale: cameraRef.current.scale, x: event.clientX - drag.current.x, y: event.clientY - drag.current.y });
  };
  const upOnEmpty = (event: MouseEvent) => {
    if (!matches(event.target, INTERACTIVE)) actions.current.onUp?.();
  };

  const atHome = camera.scale === 1 && camera.x === 0 && camera.y === 0;

  return (
    <div
      ref={box}
      data-zoom-surface
      className="min-h-[60vh] overflow-hidden"
      onPointerDown={startDrag}
      onPointerMove={moveDrag}
      onPointerUp={() => (drag.current = null)}
      onDoubleClick={upOnEmpty}
    >
      <div ref={content}>
        {/* No transform at home: a transformed parent would re-anchor fixed overlays. */}
        <div
          data-camera
          style={
            atHome
              ? undefined
              : { transform: `translate(${camera.x}px, ${camera.y}px) scale(${camera.scale})`, transformOrigin: "0 0" }
          }
        >
          {children}
        </div>
      </div>
    </div>
  );
}
