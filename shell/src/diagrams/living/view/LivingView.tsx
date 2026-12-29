// The living logo: the daemon in the middle, projects on its hexagon, and the way into one of them.
import { useEffect, useLayoutEffect, useRef, useState, type ReactNode } from "react";
import type { LivingFeed, LivingRoute } from "../types";
import { emptyChrome, type Chrome } from "./chrome";
import { createLiving, type LivingEngine } from "./engine";
import "./living.css";

export interface LivingViewProps {
  feed: LivingFeed;
  route: LivingRoute;
  onRoute: (route: LivingRoute, options?: { replace?: boolean }) => void;
  /** For tests and measurements; called once per mounted engine. */
  onEngine?: (engine: LivingEngine) => void;
}

const KEY: [string, string][] = [["#3edaec", "Working"], ["#f0903c", "Stuck"], ["#69727e", "Quiet"]];

function RadialKey() {
  return (
    <div className="living-key">
      {KEY.map(([color, text]) => (
        <span key={text}>
          <i style={{ background: color }} />
          {text}
        </span>
      ))}
      <span>
        <i className="living-ring" />
        Testing
      </span>
    </div>
  );
}

const icon = (text: string, shape: ReactNode, line?: boolean) => (
  <span>
    <svg width="10" height="10" aria-hidden="true" className={line ? "living-line" : undefined}>
      {shape}
    </svg>
    {text}
  </span>
);

function MetroKey() {
  return (
    <div className="living-key living-mkey">
      {icon("Agent run", <circle cx="5" cy="5" r="4" />)}
      {icon("Test", <rect x="1" y="1" width="8" height="8" />)}
      {icon("Fix", <path d="M5 0 10 5 5 10 0 5Z" />)}
      {icon("Failed", <path d="M2 2 8 8M8 2 2 8" />, true)}
      {icon("Passed", <path d="M1 5 4 8 9 2" />, true)}
    </div>
  );
}

/** Fills its parent, which has to give it a height. */
export function LivingView({ feed, route, onRoute, onEngine }: LivingViewProps) {
  const host = useRef<HTMLDivElement>(null);
  const canvas = useRef<HTMLCanvasElement>(null);
  const tip = useRef<HTMLDivElement>(null);
  const engine = useRef<LivingEngine | null>(null);
  const [chrome, setChrome] = useState<Chrome>(emptyChrome);
  const latest = useRef({ onRoute, onEngine });
  useLayoutEffect(() => {
    latest.current = { onRoute, onEngine };
  });
  useEffect(() => {
    const made = createLiving({
      host: host.current!,
      canvas: canvas.current!,
      tip: tip.current!,
      onNavigate: (r) => latest.current.onRoute(r),
      onChrome: setChrome,
    });
    engine.current = made;
    latest.current.onEngine?.(made);
    return () => {
      engine.current = null;
      made.destroy();
    };
  }, []);
  const { project, tree, branch, range, page } = route;
  useEffect(() => {
    engine.current?.setRoute({ project, tree, branch, range, page });
  }, [project, tree, branch, range, page]);
  useEffect(() => {
    engine.current?.setFeed(feed);
  }, [feed]);

  return (
    <div ref={host} className={chrome.stale ? "living-view living-stale" : "living-view"}>
      <canvas ref={canvas} tabIndex={0} role="img" aria-label="NucleOS at the centre, projects around it, their trees, branches and agents outward" />
      <nav className="living-crumbs" aria-label="Where you are">
        {chrome.crumbs.map((c, i) => (
          <span key={i} className={c.cls ? "living-step living-" + c.cls : "living-step"}>
            {i > 0 && <span aria-hidden="true">/</span>}
            <button type="button" title={c.text} aria-current={c.current ? "page" : undefined} onClick={() => !c.current && onRoute(c.to)}>
              {c.text}
            </button>
          </span>
        ))}
      </nav>
      <div className="living-counts">
        {chrome.words.map(([text, cls], i) => (
          <span key={i} className={"living-" + cls}>
            {text}
          </span>
        ))}
      </div>
      {chrome.metro ? <MetroKey /> : <RadialKey />}
      {chrome.range && (
        <nav className="living-range" aria-label="Time window">
          {chrome.range.items.map((r) => (
            <button key={r.text} type="button" aria-current={r.current ? "true" : undefined} onClick={() => !r.current && onRoute(r.to)}>
              {r.text}
            </button>
          ))}
          {chrome.range.older > 0 && <span title="Finished before this window">{chrome.range.older} older</span>}
        </nav>
      )}
      <div className={chrome.asof.live ? "living-asof living-live" : "living-asof"} title={chrome.asof.title || undefined}>
        {chrome.asof.text}
      </div>
      <div ref={tip} className="living-tip" />
    </div>
  );
}
