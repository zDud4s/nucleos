// §spec editor-visual-de-workflows
import { useBlocker } from "@tanstack/react-router";

export interface LeaveGuard {
  /** A navigation is waiting on an answer. */
  blocked: boolean;
  /** Let the navigation through. */
  proceed: () => void;
  /** Stay on the editor. */
  stay: () => void;
}

/**
 * Stops route changes and a window close while the draft has unsaved changes.
 *
 * Its own module so a test can mock it: `useBlocker` needs a mounted router.
 */
export function useLeaveGuard(dirty: boolean): LeaveGuard {
  const blocker = useBlocker({
    shouldBlockFn: () => dirty,
    enableBeforeUnload: () => dirty,
    disabled: !dirty,
    withResolver: true,
  });
  return {
    blocked: blocker.status === "blocked",
    proceed: () => blocker.proceed?.(),
    stay: () => blocker.reset?.(),
  };
}
