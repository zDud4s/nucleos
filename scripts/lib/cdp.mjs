/**
 * A minimal Chrome DevTools Protocol client, over the global `WebSocket` (Node >= 22).
 *
 * Extracted from `preview-why.mjs` and `csp-gate.mjs`, which each carry a private copy of the same
 * dozen lines; `phone-check.mjs` is the first caller of this one rather than a third copy. The
 * older scripts are deliberately left alone — moving them is a change of its own.
 *
 * No dependency: the browser is the system Chrome/Edge, found by the caller.
 */
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

/**
 * Wait for a freshly spawned browser to publish its debugging endpoint and return the browser-level
 * WebSocket URL.
 *
 * Port 0 plus `DevToolsActivePort` in the profile: a fixed port fails whenever somebody has devtools
 * open on something else. `describe()` supplies extra context (stderr tail, exit state) for the
 * failure message.
 */
export async function debuggerUrl(profile, { attempts = 360, describe = () => "" } = {}) {
  const portFile = join(profile, "DevToolsActivePort");
  for (let attempt = 0; attempt < attempts; attempt++) {
    if (existsSync(portFile)) {
      try {
        // The read belongs inside the `try`: the file exists for a moment before it can be read.
        const [port] = readFileSync(portFile, "utf8").split("\n");
        const response = await fetch(`http://127.0.0.1:${port.trim()}/json/version`);
        return (await response.json()).webSocketDebuggerUrl;
      } catch {
        /* the port file lands a moment before the endpoint answers */
      }
    }
    await new Promise((ok) => setTimeout(ok, 250));
  }
  throw new Error("the browser never opened a debugging port" + describe());
}

/**
 * Attach to a WebSocket debugger URL.
 *
 * Returns `{ send, onEvent, close }`. `send(method, params, sessionId)` resolves with the result
 * and rejects on a protocol error. `onEvent(handler)` receives every frame that is not a reply, as
 * `{ method, params, sessionId }`.
 */
export async function connect(url) {
  const socket = new WebSocket(url);
  await new Promise((ok, no) => {
    socket.onopen = ok;
    socket.onerror = () => no(new Error("could not attach to the browser"));
  });

  let nextId = 0;
  const pending = new Map();
  const handlers = [];

  socket.onmessage = (message) => {
    const frame = JSON.parse(message.data);
    if (frame.id !== undefined) {
      pending.get(frame.id)?.(frame);
      pending.delete(frame.id);
      return;
    }
    for (const handler of handlers) handler(frame);
  };
  socket.onclose = () => {
    // A reply that can no longer come must not leave its caller hanging.
    for (const [id, reply] of pending) reply({ id, error: { message: "the browser closed the socket" } });
    pending.clear();
  };

  function send(method, params = {}, sessionId) {
    const id = ++nextId;
    return new Promise((ok, no) => {
      pending.set(id, (frame) =>
        frame.error ? no(new Error(method + ": " + JSON.stringify(frame.error))) : ok(frame.result),
      );
      socket.send(JSON.stringify({ id, method, params, sessionId }));
    });
  }

  return {
    send,
    onEvent: (handler) => handlers.push(handler),
    close: () => socket.close(),
  };
}
