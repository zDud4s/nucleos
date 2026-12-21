// The room's canvas: the prototype's `<svg id="cv">` skeleton, with the `Engine` mounted on it.
import { forwardRef, useEffect, useImperativeHandle, useRef } from "react";
import { Engine, type EngineHandlers } from "./engine";
import type { Scene } from "./types";

export interface RoomCanvasHandle {
  /** Call before navigating: the old frame animates away while the new level grows out of `go`'s node (`in`) or shrinks back into it (`out`). */
  leave: (mode: "in" | "out", go: string[] | null, key?: string | null) => void;
}

export interface RoomCanvasProps {
  scene: Scene | null;
  /** Changes when the level changes: the camera refits instead of tweening. */
  levelKey: string;
  depth: number;
  paused: boolean;
  fire: readonly string[];
  handlers: EngineHandlers;
}

export const RoomCanvas = forwardRef<RoomCanvasHandle, RoomCanvasProps>(function RoomCanvas(
  { scene, levelKey, depth, paused, fire, handlers },
  ref,
) {
  const host = useRef<HTMLDivElement>(null);
  const engine = useRef<Engine | null>(null);
  const hand = useRef(handlers);
  hand.current = handlers;
  const lastKey = useRef<string | null>(null);
  const trans = useRef<{ ghost: SVGSVGElement; mode: "in" | "out"; go: string[] | null; anchor: { x: number; y: number; r: number } | null } | null>(null);

  useImperativeHandle(
    ref,
    () => ({
      leave: (mode, go, key) => {
        const e = engine.current;
        if (e === null) return;
        trans.current?.ghost.remove();
        trans.current = { ghost: e.ghost(), mode, go, anchor: mode === "in" ? e.nodeScreen(go, key) : null };
      },
    }),
    [],
  );

  useEffect(() => {
    const e = new Engine(host.current as HTMLElement, {
      onGo: (go, key) => hand.current.onGo(go, key),
      onUp: () => hand.current.onUp(),
      onUnfold: () => hand.current.onUnfold(),
      onAnswer: (a) => hand.current.onAnswer(a),
      onHover: (n) => hand.current.onHover(n),
    });
    engine.current = e;
    return () => {
      e.dispose();
      engine.current = null;
      lastKey.current = null;
    };
  }, []);

  useEffect(() => {
    const e = engine.current;
    if (e === null) return;
    e.setLevel(depth);
    if (scene === null) return;
    const arrive = lastKey.current !== levelKey;
    if (arrive) e.clear();
    lastKey.current = levelKey;
    e.setScene(scene, arrive);
    const t = trans.current;
    if (arrive && t !== null) {
      e.transition(t.ghost, t.mode, t.mode === "in" ? t.anchor : e.nodeScreen(t.go));
      trans.current = null;
    }
  }, [scene, levelKey, depth]);

  useEffect(() => engine.current?.setPaused(paused), [paused]);
  useEffect(() => {
    if (fire.length > 0) engine.current?.fire(fire);
  }, [fire]);

  return (
    <div className="cv" ref={host} data-testid="room-canvas">
      <svg id="cv" preserveAspectRatio="xMidYMid meet">
        <defs id="gd">
          <filter id="cmtblur" filterUnits="userSpaceOnUse" x="-3000" y="-3000" width="6000" height="6000">
            <feGaussianBlur stdDeviation="1.8" />
          </filter>
        </defs>
        <g id="gH" />
        <g id="gE" />
        <g id="gN" />
      </svg>
      <div id="older" data-older>
        ‹ older
      </div>
      <div className="hint" data-hint tabIndex={0} role="note" aria-label="Help" title="click or zoom a circle to go in · Esc or double-click to go up · drag to pan">
        ?
      </div>
    </div>
  );
});
