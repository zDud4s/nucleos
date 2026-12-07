import { useEffect, useState } from "react";

/** How long a read may take before a skeleton is drawn for it. Under this, nothing flashes. */
export const LOADING_DELAY_MS = 150;
/** Once drawn, a skeleton stays at least this long, so it is never a one-frame blink. */
export const LOADING_MIN_MS = 300;

/**
 * Whether to draw the loading state for `pending`, without the flash of a fast read.
 *
 * Off for the first {@link LOADING_DELAY_MS} of a pending read: a read that lands inside it never
 * shows a skeleton at all. Once shown, it holds for {@link LOADING_MIN_MS} so a read landing just
 * after the delay does not blink one frame of grey. The layout still reserves the content's shape
 * (the skeleton's job), so the delay changes what is drawn, never where things are.
 */
export function useDelayedLoading(pending: boolean, delay = LOADING_DELAY_MS, minimum = LOADING_MIN_MS): boolean {
  const [shown, setShown] = useState(false);
  const [since, setSince] = useState(0);

  useEffect(() => {
    if (pending) {
      if (shown) return undefined;
      const id = setTimeout(() => {
        setSince(Date.now());
        setShown(true);
      }, delay);
      return () => clearTimeout(id);
    }
    if (!shown) return undefined;
    const left = Math.max(0, minimum - (Date.now() - since));
    const id = setTimeout(() => setShown(false), left);
    return () => clearTimeout(id);
  }, [pending, shown, since, delay, minimum]);

  return shown;
}
