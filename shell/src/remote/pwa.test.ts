// @vitest-environment node
import fs from "node:fs";
import path from "node:path";
import vm from "node:vm";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

import { route } from "./sw-routing";

const shellRoot = fileURLToPath(new URL("../..", import.meta.url));
const read = (rel: string) => fs.readFileSync(path.join(shellRoot, rel), "utf8");

const ORIGIN = "https://tower.example.ts.net";
const PRECACHE = ["/offline.html", "/offline.css", "/icons/icon-192.png", "/assets/index-abc123.js"];

type Listener = (event: any) => void;

/** Run the real sw.js in a vm with a fake worker scope; returns what it registered. */
function loadWorker(reply: { status?: number; type?: string; headers?: Record<string, string> } = {}) {
  const listeners: Record<string, Listener> = {};
  const stored: string[] = [];
  const fetched: string[] = [];
  const deleted: string[] = [];
  let skipped = 0;
  let cacheName = "";
  const scope: Record<string, unknown> = {
    location: { origin: ORIGIN },
    addEventListener: (type: string, fn: Listener) => (listeners[type] = fn),
    skipWaiting: () => void skipped++,
    clients: { claim: () => Promise.reject(new Error("clients.claim must never be called")) },
    caches: {
      open: async (name: string) => {
        cacheName = name;
        return { addAll: async () => undefined, put: async (r: any) => void stored.push(r.url) };
      },
      keys: async () => ["shell-old", "shell-testbuild", "other"],
      delete: async (name: string) => void deleted.push(name),
      match: async () => undefined,
    },
    fetch: async (r: any) => {
      fetched.push(r.url);
      return {
        status: reply.status ?? 200,
        type: reply.type ?? "basic",
        headers: new Headers(reply.headers),
        clone() {
          return this;
        },
      };
    },
  };
  scope.self = scope;
  const source = read("public/sw.js")
    .replace("__BUILD_ID__", "testbuild")
    .replace("__PRECACHE__", JSON.stringify(PRECACHE));
  vm.runInNewContext(source, { ...scope, URL, Promise, Headers });
  return { listeners, stored, fetched, deleted, skipped: () => skipped, cacheName: () => cacheName };
}

function fetchEvent(url: string, init: { method?: string; mode?: string; headers?: Record<string, string> } = {}) {
  const headers = new Headers(init.headers);
  const event = {
    request: { url: ORIGIN + url, method: init.method ?? "GET", mode: init.mode ?? "cors", headers },
    responded: false,
    respondWith() {
      event.responded = true;
    },
    waitUntil() {},
  };
  return event;
}

describe("service worker routing", () => {
  const cases: [string, string, Parameters<typeof fetchEvent>[1], boolean][] = [
    ["api", "/api/sessions", {}, false],
    ["fleet stream", "/api/fleet/live", {}, false],
    ["auth", "/auth/session", {}, false],
    ["stepup", "/stepup", {}, false],
    ["sw itself", "/sw.js", {}, false],
    ["manifest", "/manifest.webmanifest", {}, false],
    ["version", "/version.json", {}, false],
    ["model", "/models/silero_vad.onnx", {}, false],
    ["docs", "/docs/index.html", {}, false],
    ["range", "/assets/a-1.js", { headers: { Range: "bytes=0-9" } }, false],
    ["post", "/assets/a-1.js", { method: "POST" }, false],
    ["event stream", "/assets/a-1.js", { headers: { Accept: "text/event-stream" } }, false],
    ["navigation", "/", { mode: "navigate" }, true],
    ["hashed asset", "/assets/a-1.js", {}, true],
    ["icon", "/icons/icon-192.png", {}, true],
    ["offline stylesheet", "/offline.css", {}, true],
    ["anything else", "/something.txt", {}, false],
  ];

  it.each(cases)("%s: respondWith only when expected", (_name, url, init, expected) => {
    const worker = loadWorker();
    const event = fetchEvent(url, init);
    worker.listeners.fetch(event);
    expect(event.responded).toBe(expected);
  });

  it.each(cases)("%s: sw.js and sw-routing.ts agree", (_name, url, init) => {
    const worker = loadWorker();
    const event = fetchEvent(url, init);
    worker.listeners.fetch(event);
    const decision = route(new URL(event.request.url), event.request);
    expect(decision !== "passthrough").toBe(event.responded);
  });

  it("another origin is never intercepted", () => {
    const worker = loadWorker();
    const event = fetchEvent("/assets/a-1.js");
    event.request.url = "https://elsewhere.example/assets/a-1.js";
    worker.listeners.fetch(event);
    expect(event.responded).toBe(false);
  });
});

describe("service worker storage", () => {
  /** Fire a fetch and let the worker's promise chain settle; returns what it put in the cache. */
  async function storedAfter(
    url: string,
    init: Parameters<typeof fetchEvent>[1],
    reply?: Parameters<typeof loadWorker>[0],
  ) {
    const worker = loadWorker(reply);
    const event = fetchEvent(url, init);
    let response: Promise<unknown> = Promise.resolve();
    let work: Promise<unknown> = Promise.resolve();
    event.respondWith = ((p: Promise<unknown>) => (response = p)) as never;
    event.waitUntil = ((p: Promise<unknown>) => (work = p)) as never;
    worker.listeners.fetch(event);
    await response;
    await work;
    return worker.stored;
  }

  it("stores a clean 200 asset", async () => {
    expect(await storedAfter("/assets/a-1.js", {})).toEqual([ORIGIN + "/assets/a-1.js"]);
  });

  it.each([
    ["Set-Cookie", { status: 200 }, { "Set-Cookie": "a=b" }],
    ["404", { status: 404 }, {}],
    ["500", { status: 500 }, {}],
    ["redirect", { status: 302 }, {}],
    ["opaque", { type: "opaque" }, {}],
  ])("never stores a response with %s", async (_name, reply, headers) => {
    expect(await storedAfter("/assets/a-1.js", {}, { ...reply, headers })).toEqual([]);
  });

  it("never stores a navigation (index.html carries a per-request nonce)", async () => {
    expect(await storedAfter("/", { mode: "navigate" })).toEqual([]);
  });
});

describe("service worker lifecycle", () => {
  it("names the cache after the build and does not skip waiting on install", async () => {
    const worker = loadWorker();
    let work: Promise<unknown> = Promise.resolve();
    worker.listeners.install({ waitUntil: (p: Promise<unknown>) => (work = p) });
    await work;
    expect(worker.cacheName()).toBe("shell-testbuild");
    expect(worker.skipped()).toBe(0);
  });

  it("activate drops only older shell- caches and never claims", async () => {
    const worker = loadWorker();
    let work: Promise<unknown> = Promise.resolve();
    worker.listeners.activate({ waitUntil: (p: Promise<unknown>) => (work = p) });
    await work;
    expect(worker.deleted).toEqual(["shell-old"]);
  });

  it("SKIP_WAITING skips, GET_BUILD answers with the build", () => {
    const worker = loadWorker();
    const sent: unknown[] = [];
    worker.listeners.message({ data: { type: "SKIP_WAITING" } });
    expect(worker.skipped()).toBe(1);
    worker.listeners.message({ data: { type: "GET_BUILD" }, ports: [{ postMessage: (m: unknown) => sent.push(m) }] });
    expect(sent).toEqual(["testbuild"]);
  });

  it("never calls skipWaiting or claim by itself in the source", () => {
    const source = read("public/sw.js");
    expect(source.match(/skipWaiting\(\)/g)).toHaveLength(1); // the SKIP_WAITING branch only
    expect(source).not.toMatch(/clients\.claim/);
  });
});

describe("build plugin", () => {
  const config = read("remote.vite.config.mjs");

  it("stamps both markers and writes version.json", () => {
    expect(read("public/sw.js")).toContain('"__BUILD_ID__"');
    expect(read("public/sw.js")).toContain("= __PRECACHE__;");
    expect(config).toContain("version.json");
    expect(config).toContain("__BUILD_ID__");
    expect(config).toContain("__PRECACHE__");
  });

  it("keeps the precache closed: no models, docs or svg", () => {
    const precacheBuilder = config.slice(config.indexOf("const precache ="));
    expect(precacheBuilder.split("\n")[0]).not.toMatch(/models|docs|svg|onnx/);
    expect(config).toMatch(/importedCss/);
    expect(config).toMatch(/static imports only/);
  });
});

describe("pwa assets", () => {
  const darkBg = /--bg:\s*(#[0-9a-fA-F]{6})/.exec(read("src/tokens.css"))![1].toLowerCase();
  const manifest = JSON.parse(read("public/manifest.webmanifest"));
  const html = read("remote.html");

  it("manifest matches spec D12 and the dark background token", () => {
    expect(manifest).toMatchObject({
      id: "/",
      scope: "/",
      start_url: "/?source=pwa",
      display: "standalone",
    });
    expect(manifest.prefer_related_applications).toBeUndefined();
    expect(manifest.theme_color.toLowerCase()).toBe(darkBg);
    expect(manifest.background_color.toLowerCase()).toBe(darkBg);
  });

  it("every manifest icon exists as a PNG of the declared size", () => {
    expect(manifest.icons.map((i: any) => i.purpose).sort()).toEqual(["any", "any", "maskable"]);
    for (const icon of manifest.icons) {
      const file = fs.readFileSync(path.join(shellRoot, "public", icon.src));
      expect(file.subarray(1, 4).toString("latin1")).toBe("PNG");
      const [w, h] = icon.sizes.split("x").map(Number);
      expect([file.readUInt32BE(16), file.readUInt32BE(20)]).toEqual([w, h]);
    }
    const apple = fs.readFileSync(path.join(shellRoot, "public/icons/apple-touch-icon-180.png"));
    expect([apple.readUInt32BE(16), apple.readUInt32BE(20)]).toEqual([180, 180]);
  });

  it("remote.html carries the PWA head tags and keeps the nonce style", () => {
    expect(html).toContain("viewport-fit=cover");
    expect(html).toContain("interactive-widget=resizes-content");
    expect(html).not.toMatch(/maximum-scale|user-scalable/);
    expect(html).toContain('<link rel="manifest" href="/manifest.webmanifest" />');
    expect(html).toContain('<link rel="apple-touch-icon" href="/icons/apple-touch-icon-180.png" />');
    expect(html).toContain('<style nonce="__CSP_NONCE__"></style>');
    const theme = /name="theme-color" content="(#[0-9a-fA-F]{6})"/.exec(html)![1].toLowerCase();
    expect(theme).toBe(darkBg);
  });

  it("the desktop index.html is unchanged by the PWA", () => {
    const index = read("index.html");
    expect(index).not.toMatch(/manifest|apple-mobile|viewport-fit/);
  });

  it("offline page has no inline style and capitalised labels", () => {
    const offline = read("public/offline.html");
    expect(offline).not.toMatch(/<style|style=/);
    expect(offline).toContain('href="/offline.css"');
    expect(offline).toMatch(/>Retry</);
  });
});
