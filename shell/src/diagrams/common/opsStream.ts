import { openStream } from "../../data/client";
import { SILENCE_MS, backoffFor } from "../../fleet/limits";
import { NdjsonSplitter } from "../../fleet/ndjson";
import { parseOpsEvent } from "./opsNdjson";
import { OPS_LIVE_PATH, type OpsConnection, type OpsEvent } from "./opsTypes";

export interface OpsStreamHandlers {
  /** Return `"resync"` to drop this connection and reconnect (the next first event is a snapshot). */
  onEvent(event: OpsEvent): void | "resync";
  onState(state: OpsConnection): void;
}

type Open = (path: string, signal: AbortSignal) => Promise<ReadableStream<Uint8Array>>;

function sleep(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve) => {
    if (signal.aborted) return resolve();
    const timer = setTimeout(done, ms);
    function done() {
      clearTimeout(timer);
      signal.removeEventListener("abort", done);
      resolve();
    }
    signal.addEventListener("abort", done);
  });
}

/**
 * Follows `GET /ops/live` until the returned function is called. Moulded on the fleet stream:
 * one AbortController per connection (the silence watchdog kills just that one), backoff that
 * resets on a snapshot, not on connect. There is no replay: a reconnect starts with a snapshot
 * that replaces everything, and a `resync` event from the daemon (or a handler asking for it)
 * is the same thing on demand.
 */
export function startOpsStream(handlers: OpsStreamHandlers, open: Open = openStream): () => void {
  const outer = new AbortController();

  void (async () => {
    let attempt = 0;
    handlers.onState("connecting");
    while (!outer.signal.aborted) {
      const link = new AbortController();
      const onOuterAbort = () => link.abort();
      outer.signal.addEventListener("abort", onOuterAbort, { once: true });
      let silence: ReturnType<typeof setTimeout> | undefined;
      const arm = () => {
        clearTimeout(silence);
        silence = setTimeout(() => link.abort(), SILENCE_MS);
      };
      try {
        arm();
        const body = await open(OPS_LIVE_PATH, link.signal);
        const reader = body.getReader();
        link.signal.addEventListener("abort", () => void reader.cancel().catch(() => undefined), { once: true });
        if (link.signal.aborted) void reader.cancel().catch(() => undefined);
        const splitter = new NdjsonSplitter();
        read: for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          arm();
          for (const text of splitter.push(value)) {
            const event = parseOpsEvent(text);
            if (event === null) continue;
            let verdict: void | "resync";
            try {
              verdict = handlers.onEvent(event);
            } catch (error) {
              console.error("ops: could not apply an event", error);
              continue;
            }
            if (event.t === "snapshot") {
              attempt = 0;
              handlers.onState("live");
            }
            if (verdict === "resync" || event.t === "resync") {
              link.abort();
              void reader.cancel().catch(() => undefined);
              break read;
            }
          }
        }
      } catch {
        // Refused, dropped or aborted: all the same to the loop below.
      } finally {
        clearTimeout(silence);
        outer.signal.removeEventListener("abort", onOuterAbort);
      }
      if (outer.signal.aborted) return;
      handlers.onState("reconnecting");
      await sleep(backoffFor(attempt), outer.signal);
      attempt += 1;
    }
  })();

  return () => outer.abort();
}
