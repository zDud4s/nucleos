/*
 * NucleOS remote service worker. Deliberately small: the app does not work without the tower, so
 * the cache holds only the offline page and the entry's immutable files.
 *
 * The two markers below are replaced at build time by the plugin in `remote.vite.config.mjs`.
 * The routing rules mirror `src/remote/sw-routing.ts`; `pwa.test.ts` checks both agree.
 *
 * Never calls skipWaiting or takes over clients by itself: the page asks (SKIP_WAITING) when the
 * user taps the update button.
 */
const BUILD = "__BUILD_ID__";
const PRECACHE = __PRECACHE__;
const CACHE = "shell-" + BUILD;

const NETWORK_ONLY = ["/stepup", "/sw.js", "/manifest.webmanifest", "/version.json"];

function route(url, request) {
  if (request.method !== "GET") return "passthrough";
  if (request.headers.get("range") !== null) return "passthrough";
  if ((request.headers.get("accept") || "").includes("text/event-stream")) return "passthrough";
  if (url.origin !== self.location.origin) return "passthrough";
  const path = url.pathname;
  if (path === "/api" || path === "/auth" || path.startsWith("/api/") || path.startsWith("/auth/")) {
    return "passthrough";
  }
  if (NETWORK_ONLY.includes(path)) return "passthrough";
  if (path.startsWith("/models/") || path.startsWith("/docs/")) return "passthrough";
  if (request.mode === "navigate") return "navigate";
  // `offline.css` is precached so the offline page keeps its styling.
  if (path === "/offline.css" || path.startsWith("/assets/") || path.startsWith("/icons/")) return "cache-first";
  return "passthrough";
}

/** Only a clean, same-origin 200 without cookies is ever stored. */
function storable(response) {
  return response.status === 200 && response.type === "basic" && !response.headers.has("set-cookie");
}

self.addEventListener("install", (event) => {
  event.waitUntil(caches.open(CACHE).then((cache) => cache.addAll(PRECACHE)));
});

self.addEventListener("activate", (event) => {
  event.waitUntil(
    caches
      .keys()
      .then((names) =>
        Promise.all(names.filter((n) => n.startsWith("shell-") && n !== CACHE).map((n) => caches.delete(n))),
      ),
  );
});

self.addEventListener("message", (event) => {
  const type = event.data && event.data.type;
  if (type === "SKIP_WAITING") self.skipWaiting();
  // The page listens on the port it sends along and expects the bare id.
  else if (type === "GET_BUILD" && event.ports[0]) event.ports[0].postMessage(BUILD);
});

self.addEventListener("fetch", (event) => {
  const request = event.request;
  const kind = route(new URL(request.url), request);
  if (kind === "navigate") {
    event.respondWith(fetch(request).catch(() => caches.match("/offline.html")));
  } else if (kind === "cache-first") {
    event.respondWith(
      caches.match(request).then(
        (hit) =>
          hit ||
          fetch(request).then((response) => {
            if (storable(response)) {
              const copy = response.clone();
              event.waitUntil(caches.open(CACHE).then((cache) => cache.put(request, copy)));
            }
            return response;
          }),
      ),
    );
  }
});
