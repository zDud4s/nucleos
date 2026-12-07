/**
 * `@tauri-apps/api/event`, for a page that is not inside Tauri.
 *
 * The sibling of `tauri.ts`, aliased the same way. `Voice.tsx`, `Files.tsx` and
 * `data/conversation.ts` call `listen()` from an effect, and outside Tauri that reaches for
 * `window.__TAURI_INTERNALS__.transformCallback`, which is not there; the throw in a passive
 * effect would take the whole window to the error boundary.
 *
 * It does nothing, on purpose: these events are pushed by the Rust side and the preview has none,
 * and a fixture that invented them would show a núcleo saying things no daemon said.
 *
 * The unlisten is a real function and not `undefined`: every caller stores it and calls it on
 * cleanup.
 */

/** What `listen` hands back — the same shape the real module promises. */
export type UnlistenFn = () => void;

export async function listen<T>(
  _event: string,
  _handler: (event: { event: string; id: number; payload: T }) => void,
): Promise<UnlistenFn> {
  return () => {
    /* Nothing was ever subscribed, so there is nothing to undo. */
  };
}

/**
 * `once`, for completeness rather than for a caller.
 *
 * Nothing in `src/` uses it today; the alias replaces the whole module, so an import of `once`
 * would otherwise fail to resolve at build time.
 */
export async function once<T>(
  event: string,
  handler: (event: { event: string; id: number; payload: T }) => void,
): Promise<UnlistenFn> {
  return listen(event, handler);
}

/**
 * `emit`, refusing rather than pretending.
 *
 * `invoke` in `tauri.ts` throws for every command it does not know, and this
 * follows it: a preview that silently swallowed an emit would let a page look
 * as though it had told the núcleo something.
 */
export async function emit(event: string): Promise<void> {
  throw new Error(`the preview has no núcleo to emit("${event}") to`);
}
