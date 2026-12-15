import { useEffect, useRef, useState } from "react";
import { LINK_NEUTRAL } from "./encoding";
import type { OpsStore } from "./opsStore";
import type { OpsTransition } from "./opsTypes";
import { usePause } from "./Pause";

/** One pass along a link, in ms. After it the link is still again; never "always on". */
export const COMET_MS = 1200;

interface Active {
  seq: number;
  d: string;
  hue: string;
}

/**
 * The comet layer. It fires ONLY from a real transition event delivered by the store: not when
 * the layer mounts, not when a link is created or recreated, not on navigation (a snapshot never
 * reaches `onTransition`). One pass of ~1.2 s per event. While paused nothing starts and what is
 * running is frozen (motion.css) and kept until play resumes.
 *
 * `resolve` maps a transition to the link it travels along (the SVG path `d`), or `null` when no
 * drawn link corresponds to it.
 */
export function CometLayer({
  store,
  resolve,
  hueFor,
}: {
  store: OpsStore;
  resolve: (row: OpsTransition) => string | null;
  hueFor?: (row: OpsTransition) => string;
}) {
  const { paused } = usePause();
  const pausedRef = useRef(paused);
  pausedRef.current = paused;
  const resolveRef = useRef(resolve);
  resolveRef.current = resolve;
  const hueRef = useRef(hueFor);
  hueRef.current = hueFor;
  const [active, setActive] = useState<Active[]>([]);

  useEffect(() => {
    const timers = new Set<ReturnType<typeof setTimeout>>();
    const retire = (seq: number) => {
      const timer = setTimeout(() => {
        timers.delete(timer);
        if (pausedRef.current) return retire(seq);
        setActive((list) => list.filter((c) => c.seq !== seq));
      }, COMET_MS + 150);
      timers.add(timer);
    };
    const off = store.onTransition((row) => {
      if (pausedRef.current) return;
      const d = resolveRef.current(row);
      if (d === null) return;
      setActive((list) => [...list.filter((c) => c.seq !== row.seq), { seq: row.seq, d, hue: hueRef.current?.(row) ?? LINK_NEUTRAL }]);
      retire(row.seq);
    });
    return () => {
      off();
      for (const timer of timers) clearTimeout(timer);
    };
  }, [store]);

  return (
    <g data-comet-layer="true" aria-hidden="true">
      {active.map((c) => (
        <circle
          key={c.seq}
          className="dv-comet"
          r={3}
          fill={c.hue}
          style={{ offsetPath: `path("${c.d}")` }}
          data-comet={c.seq}
          onAnimationEnd={() => setActive((list) => list.filter((x) => x.seq !== c.seq))}
        />
      ))}
    </g>
  );
}
