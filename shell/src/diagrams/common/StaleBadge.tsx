import "./badge.css";
import type { OpsSnapshot } from "./opsTypes";

/** True when the diagram's skeleton no longer matches the code: the snapshot says so, or its fingerprint differs from the one the diagram was drawn from. */
export function isSkeletonStale(snapshot: OpsSnapshot | null, drawnFrom?: string): boolean {
  if (snapshot === null) return false;
  if (snapshot.skeleton_stale === true) return true;
  return drawnFrom !== undefined && snapshot.skeleton !== undefined && snapshot.skeleton !== drawnFrom;
}

/**
 * Marks a diagram whose skeleton is out of date, so it never lies silently (spec §0.2). Neutral
 * (grey, solid): stale is not a state hue and not "stuck". Renders nothing when fresh.
 */
export function StaleBadge({ stale, title = "skeleton out of date" }: { stale: boolean; title?: string }) {
  if (!stale) return null;
  return (
    <span className="dv-stale-badge" role="status" title={title} data-stale="true">
      stale
    </span>
  );
}
