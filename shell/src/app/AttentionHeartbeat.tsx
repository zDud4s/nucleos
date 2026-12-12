import { useEffect } from "react";
import { postAttention } from "../data/system";

/** How often a focused, recently-used window says someone is here. */
const HEARTBEAT_MS = 15000;

/** Input older than this no longer counts as a person being here. */
const INPUT_WINDOW_MS = 45000;

const INPUT_EVENTS = ["mousemove", "mousedown", "keydown", "wheel", "scroll", "touchstart"] as const;

/** Capture, because `scroll` does not bubble from inner panes. */
const LISTEN = { passive: true, capture: true } as const;

/**
 * Tells the núcleo that a person is at the machine — and, far more importantly,
 * stops telling it the moment they are not.
 *
 * The autopilot reads this to decide whether it may work unattended. A heartbeat that ignored
 * visibility would mark the owner present for as long as the app runs, which for a tray app is
 * *always*, and unattended work would never start. The silence when the window is hidden is the
 * signal, not an optimisation.
 *
 * So nothing is posted while `document.visibilityState` is not `visible`, and the interval is torn
 * down rather than skipped. Coming back posts immediately rather than up to thirty seconds later.
 *
 * It renders nothing, and lives in the AppShell because it is a fact about the *window*: a page
 * that owned it would stop the heartbeat by being navigated away from.
 */
export function AttentionHeartbeat() {
  useEffect(() => {
    let timer: ReturnType<typeof setInterval> | null = null;

    // Mount counts as input: the window was just opened or restored by somebody.
    let lastInputAt = Date.now();

    function onInput() {
      lastInputAt = Date.now();
    }

    function present(): boolean {
      return (
        document.visibilityState === "visible" &&
        document.hasFocus() &&
        Date.now() - lastInputAt < INPUT_WINDOW_MS
      );
    }

    function beat() {
      // Visible is not enough: a focused-or-not window left open on a second monitor is not a
      // person. Focus AND recent input, or stay silent and let the server window lapse.
      if (!present()) return;
      // A failed heartbeat is not worth a message. The daemon restarting, a
      // rotated token — the next beat sorts it out, and there is nothing here
      // for a person to do about it.
      void postAttention().catch(() => {});
    }

    function stop() {
      if (timer === null) return;
      clearInterval(timer);
      timer = null;
    }

    function start() {
      if (timer !== null) return;
      beat();
      timer = setInterval(beat, HEARTBEAT_MS);
    }

    function onVisibilityChange() {
      if (document.visibilityState === "visible") start();
      else stop();
    }

    function onInputEvent() {
      const wasIdle = !present();
      onInput();
      // First input after an idle spell beats at once instead of waiting for the next tick.
      if (wasIdle) beat();
    }

    document.addEventListener("visibilitychange", onVisibilityChange);
    window.addEventListener("focus", onInputEvent);
    for (const name of INPUT_EVENTS) window.addEventListener(name, onInputEvent, LISTEN);
    // Mount is a visibility decision like any other: a window that opens into
    // the tray, or a webview created hidden, must not beat once on the way past.
    onVisibilityChange();

    return () => {
      document.removeEventListener("visibilitychange", onVisibilityChange);
      window.removeEventListener("focus", onInputEvent);
      for (const name of INPUT_EVENTS) window.removeEventListener(name, onInputEvent, LISTEN);
      stop();
    };
  }, []);

  return null;
}
