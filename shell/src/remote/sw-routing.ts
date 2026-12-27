/**
 * What the service worker does with a request. Pure, so vitest can prove the table of spec R3
 * without a worker. `public/sw.js` carries a hand-kept copy of the same rules (it is not bundled);
 * `pwa.test.ts` runs the real worker against this function so the two cannot drift.
 */
export type Route =
  | "passthrough" // no `respondWith`: the browser handles the request as if no worker existed
  | "navigate" // network first, `/offline.html` only when the network fails; never stored
  | "cache-first"; // immutable, hashed files: cache, then network, store only a clean 200

export interface RouteRequest {
  method: string;
  mode?: string;
  /** Lower-cased header name to value. */
  headers: { get(name: string): string | null };
}

/** Same-origin paths that must always reach the network and never touch the cache. */
const NETWORK_ONLY = new Set(["/stepup", "/sw.js", "/manifest.webmanifest", "/version.json"]);

export function route(url: URL, request: RouteRequest, origin: string = url.origin): Route {
  // 1. Not ours to answer: other methods, ranges, event streams, other origins.
  if (request.method !== "GET") return "passthrough";
  if (request.headers.get("range") !== null) return "passthrough";
  if ((request.headers.get("accept") ?? "").includes("text/event-stream")) return "passthrough";
  if (url.origin !== origin) return "passthrough";

  const path = url.pathname;
  // 2. The authenticated surface, streams and downloads included.
  if (path === "/api" || path === "/auth" || path.startsWith("/api/") || path.startsWith("/auth/")) {
    return "passthrough";
  }
  // 3. Always fresh.
  if (NETWORK_ONLY.has(path)) return "passthrough";
  // 4. Large or served-live assets stay out.
  if (path.startsWith("/models/") || path.startsWith("/docs/")) return "passthrough";
  // 5. Navigations: network first. index.html is never stored (a nonce per request).
  if (request.mode === "navigate") return "navigate";
  // 6. Immutable files, and the offline page's stylesheet (part of the build id, so a change ships).
  if (path === "/offline.css" || path.startsWith("/assets/") || path.startsWith("/icons/")) return "cache-first";
  // 7. Everything else.
  return "passthrough";
}
