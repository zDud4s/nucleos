import { useSyncExternalStore } from "react";

/**
 * The phone layout's media query: the one definition every page variant shares. A narrow window, or
 * a touch screen too short for the desktop frame (a phone held sideways). The phone `@media` blocks
 * in the stylesheets repeat it verbatim.
 */
export const PHONE_QUERY = "(max-width: 40rem), (max-height: 30rem) and (pointer: coarse)";

function hasMatchMedia(): boolean {
  return typeof window !== "undefined" && typeof window.matchMedia === "function";
}

function subscribe(onChange: () => void): () => void {
  if (!hasMatchMedia()) return () => undefined;
  const query = window.matchMedia(PHONE_QUERY);
  query.addEventListener("change", onChange);
  return () => query.removeEventListener("change", onChange);
}

function snapshot(): boolean {
  return hasMatchMedia() ? window.matchMedia(PHONE_QUERY).matches : false;
}

/** True on a phone viewport. False where `matchMedia` is missing (jsdom, happy-dom). */
export function useIsPhone(): boolean {
  return useSyncExternalStore(subscribe, snapshot, () => false);
}
