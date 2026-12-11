import { useCallback, useEffect, useState } from "react";
import { inTauri } from "./desktop-toast";

/**
 * The colour theme the owner chose: follow the operating system, or force light or dark.
 *
 * Stored in `localStorage` with the two listeners `notch-providers.ts` explains: `storage` carries a
 * change to the other windows (the notch, quick capture), `CHANGED` carries it within this one.
 *
 * What the stylesheets read is `data-theme` on `:root`, always the **resolved** value, "light" or
 * "dark" and never "system": dark is the default `:root`, and every light override keys off
 * `:root[data-theme="light"]`. `applyTheme` sets it, and re-sets it when the OS preference changes
 * while the choice is "system".
 */

export type ThemeChoice = "system" | "light" | "dark";

const KEY = "nucleos.theme";
const CHANGED = "nucleos:theme";
const LIGHT_QUERY = "(prefers-color-scheme: light)";

/** The stored choice; a missing or unrecognised value is "system". */
export function readTheme(): ThemeChoice {
  try {
    const raw = window.localStorage.getItem(KEY);
    return raw === "light" || raw === "dark" ? raw : "system";
  } catch {
    return "system";
  }
}

/** Store the choice, apply it here and tell the hooks of this window. */
export function writeTheme(choice: ThemeChoice): void {
  try {
    window.localStorage.setItem(KEY, choice);
  } catch {
    // Nothing to do: the choice holds in this window until it closes.
  }
  applyTheme();
  window.dispatchEvent(new Event(CHANGED));
}

function systemPrefersLight(): boolean {
  return typeof window.matchMedia === "function" && window.matchMedia(LIGHT_QUERY).matches;
}

/** The theme drawn right now: the choice, with "system" resolved through the OS preference. */
export function resolveTheme(choice: ThemeChoice = readTheme()): "light" | "dark" {
  if (choice === "system") return systemPrefersLight() ? "light" : "dark";
  return choice;
}

/** Set `data-theme` from the stored choice, and ask the desktop host to match its title bar. */
export function applyTheme(): void {
  const choice = readTheme();
  document.documentElement.dataset.theme = resolveTheme(choice);
  if (inTauri()) {
    // A window without the permission (the notch) rejects; its title bar is not drawn anyway.
    void import("@tauri-apps/api/window")
      .then(({ getCurrentWindow }) => getCurrentWindow().setTheme(choice === "system" ? null : choice))
      .catch(() => undefined);
  }
}

/**
 * Apply the theme now and keep it applied: when the OS preference flips, and when another window
 * changes the stored choice. Call once per window, before the first render.
 */
export function startTheme(): void {
  applyTheme();
  if (typeof window.matchMedia === "function") {
    window.matchMedia(LIGHT_QUERY).addEventListener?.("change", () => {
      if (readTheme() === "system") applyTheme();
    });
  }
  window.addEventListener("storage", (event) => {
    if (event.key === KEY) applyTheme();
  });
}

/** The choice, and a way to change it. */
export function useTheme(): [ThemeChoice, (choice: ThemeChoice) => void] {
  const [choice, setChoice] = useState(readTheme);

  useEffect(() => {
    const reread = () => setChoice(readTheme());
    const heard = (event: StorageEvent) => {
      if (event.key === KEY) reread();
    };
    window.addEventListener("storage", heard);
    window.addEventListener(CHANGED, reread);
    return () => {
      window.removeEventListener("storage", heard);
      window.removeEventListener(CHANGED, reread);
    };
  }, []);

  const set = useCallback((next: ThemeChoice) => {
    setChoice(next);
    writeTheme(next);
  }, []);

  return [choice, set];
}
