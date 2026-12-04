/**
 * Where the window was when it was last closed.
 *
 * The router keeps its location in memory (see `router.tsx`: a `tauri://` origin has no
 * meaningful URL path), so the location is remembered here and handed back as the router's
 * first entry. `localStorage`, not the daemon: it is per window, must be readable before the
 * first request, and a starting daemon must not decide where the app opens.
 */

const KEY = "nucleos.last-place";

/**
 * The paths a remembered location is allowed to be.
 *
 * Checked, not trusted: the string comes from editable storage and goes straight to the router.
 * Narrow on purpose (absolute path, no scheme, no host, no `..`); anything else falls back to
 * Home rather than being repaired.
 */
function looksLikeAPath(value: string): boolean {
  if (!value.startsWith("/")) return false;
  if (value.startsWith("//")) return false;
  if (value.includes("..")) return false;
  if (value.length > 512) return false;
  return true;
}

/**
 * The quick-capture window's route (`QUICK_CAPTURE_PATH` in `router.tsx`). Repeated here rather than
 * imported because `router.tsx` pulls in every page and this module is also loaded by the notch.
 * That window shares this storage, and what it resolves to must never become the place the main
 * window reopens on.
 */
const QUICK_CAPTURE_ROUTE = "/quick-capture";

function isQuickCapturePath(path: string): boolean {
  return (path.split(/[?#]/, 1)[0] ?? path) === QUICK_CAPTURE_ROUTE;
}

/**
 * Where to open, or `/` when there is nothing sensible to reopen.
 *
 * A storage that throws (private mode, locked-down webview, quota) is not an error path: the
 * feature is a convenience and must never block startup.
 */
export function lastPlace(): string {
  try {
    const stored = window.localStorage.getItem(KEY);
    if (stored === null || !looksLikeAPath(stored)) return "/";
    return stored;
  } catch {
    return "/";
  }
}

/** Remembers where the window is now. Silent on a storage that refuses, for the reason above. */
export function rememberPlace(path: string): void {
  try {
    if (isQuickCapturePath(path)) return;
    if (looksLikeAPath(path)) window.localStorage.setItem(KEY, path);
  } catch {
    // Nothing to do: the next launch opens on Home.
  }
}
