import type { ReactNode } from "react";

export interface PageTransitionProps {
  /** Changes when the page changes: the transition replays whenever it does. */
  routeKey: string;
  children: ReactNode;
}

/**
 * The T3 page entrance: the new page slides in from `--t3-slide` and fades up, once, on arrival.
 *
 * Enter only, on purpose: holding the old page to play an exit makes every navigation wait for
 * the animation, and the owner's complaint is a UI that is slow to read, not one that lacks
 * ceremony. `prefers-reduced-motion` is clamped globally in `base.css`, so this needs no query.
 * Key it by the route's first segment, not the full path: tabs inside one page must not replay it.
 */
export function PageTransition({ routeKey, children }: PageTransitionProps) {
  return (
    <div key={routeKey} className="ui-page-transition">
      {children}
    </div>
  );
}
