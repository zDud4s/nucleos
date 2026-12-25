/**
 * Does every route fit a phone? A manual check, not a gate (spec R9.5, D11).
 *
 * Drives the system Chrome/Edge over CDP, no Playwright. Loads the preview bundle (`dist-preview`,
 * the app's real shared code on fixtures) at two phone viewports with mobile emulation and touch,
 * and for every route in `NAV_PATHS` except `/waiting` checks:
 *   (a) the page does not scroll sideways (`scrollWidth <= innerWidth`), naming the first
 *       elements that stick out;
 *   (b) visible tap targets are at least 44x44 CSS px (prose links and `data-tap-exempt` excused);
 *   (c) `main` rendered text, the error boundary did not, and the console stayed free of errors.
 * What a tier enforces is in `TIERS` below (R7).
 *
 * Usage (from PowerShell, repo root):
 *   node scripts/phone-check.mjs --build            build dist-preview first (otherwise reuse it)
 *   node scripts/phone-check.mjs --report           print findings, always exit 0 (first run)
 *   node scripts/phone-check.mjs --desktop          the desktop guard instead of the phone check:
 *                                                   render 1200x800 and 1440x900, compare layout
 *                                                   hashes with the baseline in C:\nucleos-dev\scratch\
 *                                                   (outside git). A missing baseline is written.
 *   node scripts/phone-check.mjs --desktop --update-baseline   accept the current render
 *   node scripts/phone-check.mjs --ci               gate mode: tier 1/2 routes only; exits 0 (skips)
 *                                                   when no browser exists. Not wired into gates.sh yet.
 *   node scripts/phone-check.mjs /runs /feed        only these routes
 *
 * Exit codes: 0 clean (or --report), 1 findings, 2 the harness failed (no browser, no bundle, the
 * emulation did not take, a route without a tier...). `--remote` (serving `dist-remote` on a
 * simulated transport) is deferred.
 */

import { spawn } from "node:child_process";
import { createServer } from "node:http";
import { existsSync, readFileSync } from "node:fs";
import { mkdir, mkdtemp, readFile, writeFile } from "node:fs/promises";
import { createHash, randomInt } from "node:crypto";
import { tmpdir } from "node:os";
import { delimiter, dirname, extname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { ownUntilExit } from "./leave-nothing-behind.mjs";
import { connect, debuggerUrl } from "./lib/cdp.mjs";

const ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const SHELL = join(ROOT, "shell");
const OUT = join(SHELL, "dist-preview");
const BASELINE_DIR = "C:/nucleos-dev/scratch";
const BASELINE_FILE = join(BASELINE_DIR, "phone-check-desktop-baseline.json");

const PHONES = [
  { width: 360, height: 780 },
  { width: 390, height: 844 },
];
const DESKTOPS = [
  { width: 1200, height: 800 },
  { width: 1440, height: 900 },
];
const MIN_TARGET = 44;
/** How long a route gets to put text in `main` before that is itself a finding. */
const READY_TIMEOUT = 20_000;

/**
 * What each tier enforces (R7). `targets`: 44px tap targets. `overflow`: "page" is the document
 * scrolling sideways, "body" is only `body` doing so. Tier 0 is Operation, which is out of scope:
 * measured and printed, never counted.
 */
const TIERS = {
  0: { targets: false, overflow: "page", enforced: false },
  1: { targets: true, overflow: "page", enforced: true },
  2: { targets: true, overflow: "page", enforced: true },
  3: { targets: false, overflow: "page", enforced: true },
  4: { targets: false, overflow: "body", enforced: true },
};
/** Route -> tier, by the path in `nav.ts`. A route missing here is a harness failure, so a new page cannot slip by. */
const ROUTE_TIER = {
  "/chats": 1, "/runs": 1, "/": 1, "/projects": 1, "/feed": 1, "/autopilot": 1, "/system": 1,
  "/operation": 0,
  "/brain": 2, "/agents": 2, "/teams": 2, "/mail": 2, "/calendar": 2, "/contacts": 2,
  "/analytics": 3, "/council": 3, "/voice": 3, "/files": 3,
  "/web": 4,
};
const SKIPPED_ROUTES = new Set(["/waiting"]);

/* ------------------------------------------------------------------ arguments */

const argv = process.argv.slice(2);
const flags = new Set(argv.filter((a) => a.startsWith("--")));
const KNOWN = new Set(["--build", "--report", "--desktop", "--update-baseline", "--ci"]);
const unknown = [...flags].find((f) => !KNOWN.has(f));
const only = argv.filter((a) => !a.startsWith("--"));

function die(message) {
  console.error("phone-check: " + message);
  process.exit(2);
}
if (unknown) die(`unknown flag ${unknown}${unknown === "--remote" ? " (deferred)" : ""}`);

/* ------------------------------------------------------------------ routes */

const navSource = readFileSync(join(SHELL, "src/app/nav.ts"), "utf8");
// NAV_PATHS is `NAV_ITEMS.map(path)`; every item spells `path: "/x"` literally.
const allRoutes = [...new Set([...navSource.matchAll(/\bpath:\s*"(\/[^"]*)"/g)].map((m) => m[1]))];
if (allRoutes.length === 0) die("found no routes in shell/src/app/nav.ts");
const untiered = allRoutes.filter((r) => !SKIPPED_ROUTES.has(r) && !(r in ROUTE_TIER));
if (untiered.length > 0) die("routes with no tier in phone-check.mjs: " + untiered.join(", "));
const routes = allRoutes.filter(
  (r) =>
    !SKIPPED_ROUTES.has(r) &&
    (only.length === 0 || only.includes(r)) &&
    (!flags.has("--ci") || [1, 2].includes(ROUTE_TIER[r])), // --ci: tier 1/2 only
);
if (routes.length === 0) die("no route selected");

/* ------------------------------------------------------------------ the build */

if (flags.has("--build")) {
  console.log("phone-check: building the preview bundle…");
  // Vite's own entry through this Node, not `npx`: a `.cmd` shim needs a shell on Windows.
  const build = spawn(
    process.execPath,
    [join(SHELL, "node_modules/vite/bin/vite.js"), "build", "--config", "preview.vite.config.mjs", "--logLevel", "warn"],
    { cwd: SHELL, stdio: "inherit" },
  );
  const code = await new Promise((ok) => build.on("close", ok));
  if (code !== 0) die(`the preview bundle did not build (vite exited ${code})`);
}
if (!existsSync(join(OUT, "preview.html"))) {
  die(`no ${join(OUT, "preview.html")} — run with --build`);
}

/* ------------------------------------------------------------------ the browser */

// Copied from scripts/csp-gate.mjs, so the two cannot disagree about where Chromium lives.
function findBrowser() {
  const override = process.env.NUCLEOS_PHONE_CHECK_BROWSER ?? process.env.NUCLEOS_CSP_BROWSER;
  if (override) {
    if (existsSync(override)) return override;
    die("the browser override names " + override + ", which does not exist");
  }
  const browsers =
    process.platform === "win32"
      ? [
          "C:/Program Files/Google/Chrome/Application/chrome.exe",
          "C:/Program Files (x86)/Google/Chrome/Application/chrome.exe",
          "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
          "C:/Program Files/Microsoft/Edge/Application/msedge.exe",
        ]
      : process.platform === "darwin"
        ? [
            "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome",
            "/Applications/Chromium.app/Contents/MacOS/Chromium",
            "/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge",
          ]
        : ["google-chrome", "google-chrome-stable", "chromium", "chromium-browser", "microsoft-edge"];
  const browser =
    process.platform === "win32" || process.platform === "darwin"
      ? browsers.find((path) => existsSync(path))
      : browsers
          .flatMap((name) => (process.env.PATH ?? "").split(delimiter).map((dir) => join(dir, name)))
          .find((path) => existsSync(path));
  if (browser) return browser;
  if (flags.has("--ci")) {
    // Fails open: a machine without a browser cannot run this check, which is not a finding.
    console.warn("phone-check: --ci: no Chromium found, skipping (fail open).");
    process.exit(0);
  }
  die(
    "no Chromium found. Looked for " + browsers.join(", ") + ".\n" +
      "  Set NUCLEOS_PHONE_CHECK_BROWSER to a browser executable to override this search.",
  );
}
const browser = findBrowser();

/* ------------------------------------------------------------------ the server */

const conf = JSON.parse(await readFile(join(SHELL, "src-tauri/tauri.conf.json"), "utf8"));
const csp = Object.entries(conf.app.security.csp)
  .map(([directive, value]) => `${directive} ${value}`)
  .join("; ");

const TYPES = {
  ".html": "text/html", ".js": "text/javascript", ".css": "text/css", ".woff2": "font/woff2",
  ".svg": "image/svg+xml", ".png": "image/png", ".json": "application/json",
};
const VIEWPORT_META = '<meta name="viewport" content="width=device-width, initial-scale=1.0" />';

/** Same emulation of Tauri's per-load style nonce as `preview-why.mjs` and `csp-gate.mjs`. */
function stampNonces(html) {
  const nonces = [];
  const stamped = html.replace(/<style(?![^>]*\snonce=)/g, () => {
    const nonce = String(randomInt(1, 2 ** 48 - 1));
    nonces.push(nonce);
    return `<style nonce="${nonce}"`;
  });
  if (nonces.length === 0) return { html, policy: csp };
  const policy = csp
    .split("; ")
    .map((d) => (d.startsWith("style-src ") ? d + " " + nonces.map((n) => `'nonce-${n}'`).join(" ") : d))
    .join("; ");
  return { html: stamped, policy };
}

/**
 * `preview.html` has no viewport meta, which `index.html` (the real app) does. Without one a
 * `mobile: true` page lays out at 980px and every width check would measure the wrong page, so the
 * server adds the same tag. Only when absent, only in what it serves.
 */
function withViewport(html) {
  return /name=["']viewport["']/.test(html) ? html : html.replace(/<head[^>]*>/i, (m) => m + VIEWPORT_META);
}

const server = createServer(async (request, response) => {
  try {
    const url = new URL(request.url, "http://127.0.0.1");
    const file = url.pathname === "/" ? join(OUT, "preview.html") : join(OUT, decodeURIComponent(url.pathname));
    if (!file.startsWith(OUT) || !existsSync(file)) {
      response.statusCode = 404;
      response.end("not here");
      return;
    }
    const raw = await readFile(file);
    const html = extname(file) === ".html";
    const { html: body, policy } = html ? stampNonces(withViewport(raw.toString("utf8"))) : { policy: csp };
    response.setHeader("Content-Security-Policy", policy);
    response.setHeader("Content-Type", TYPES[extname(file)] ?? "application/octet-stream");
    response.end(html ? body : raw);
  } catch {
    response.statusCode = 500;
    response.end("error");
  }
});
await new Promise((ok) => server.listen(0, "127.0.0.1", ok));
const origin = `http://127.0.0.1:${server.address().port}`;

const profile = await mkdtemp(join(tmpdir(), "nucleos-phone-"));
const chromium = spawn(
  browser,
  ["--headless=new", "--remote-debugging-port=0", `--user-data-dir=${profile}`, "--no-first-run",
   "--no-default-browser-check", "--disable-gpu", "about:blank"],
  { stdio: ["ignore", "ignore", "pipe"] },
);
let browserTail = "";
chromium.stderr.on("data", (chunk) => {
  browserTail = (browserTail + chunk.toString("utf8")).slice(-4000);
});
/* Everything below can fail. None of it can leave the browser or its profile behind. */
ownUntilExit(chromium, profile);

/* ------------------------------------------------------------------ the page-side probes */

const READY = `(() => {
  const main = document.querySelector('main, [role="main"]');
  return !!main && main.innerText.trim().length > 0;
})()`;
const BOUNDARY = `document.body.innerText.includes("Something went wrong")`;

/** Runs in the page. Returns plain JSON; every selector is spelled out in R9.5. */
const MEASURE = `(() => {
  const W = window.innerWidth;
  const name = (el) => {
    const cls = typeof el.className === "string" ? el.className.trim().split(/\\s+/).filter(Boolean).slice(0, 2) : [];
    return el.tagName.toLowerCase() + (el.id ? "#" + el.id : "") + cls.map((c) => "." + c).join("");
  };
  // An ancestor that clips or scrolls (below <body>) means a wide child is not the page's problem.
  const clipped = (el) => {
    for (let p = el.parentElement; p && p !== document.body; p = p.parentElement) {
      if (getComputedStyle(p).overflowX !== "visible") return true;
    }
    return false;
  };
  const out = {
    innerWidth: W,
    docWidth: document.documentElement.scrollWidth,
    bodyWidth: document.body.scrollWidth,
    wide: [],
    small: [],
  };
  if (out.docWidth > W || out.bodyWidth > W) {
    for (const el of document.body.querySelectorAll("*")) {
      const r = el.getBoundingClientRect();
      if (r.width === 0 || r.height === 0 || r.right <= W + 0.5) continue;
      if (getComputedStyle(el).position === "fixed" || clipped(el)) continue;
      out.wide.push(name(el) + " right=" + Math.round(r.right));
      if (out.wide.length === 5) break;
    }
  }
  const TARGETS = 'a, button, [role="button"], [role="tab"], [role="menuitem"], [role="switch"], [role="checkbox"], input, select, summary';
  for (const el of document.querySelectorAll(TARGETS)) {
    if (el.closest("[data-tap-exempt], [hidden], [inert]")) continue;
    if (el.tagName === "INPUT" && el.type === "hidden") continue;
    const style = getComputedStyle(el);
    if (style.visibility === "hidden" || style.display === "none") continue;
    // A prose link: an inline <a> sharing its line with the sentence it belongs to.
    if (el.tagName === "A" && style.display === "inline" &&
        [...el.parentNode.childNodes].some((n) => n.nodeType === 3 && n.textContent.trim() !== "")) continue;
    // A native checkbox/radio is tapped through its label.
    const box = (el.type === "checkbox" || el.type === "radio") && el.closest("label") ? el.closest("label") : el;
    const r = box.getBoundingClientRect();
    if (r.width === 0 || r.height === 0) continue;
    // Visually-hidden inputs (1px, clipped) are a custom control's plumbing, not a target.
    if (r.width <= 2 && r.height <= 2) continue;
    if (r.width < ${MIN_TARGET} || r.height < ${MIN_TARGET}) {
      const label = (el.getAttribute("aria-label") || el.innerText || "").trim().replace(/\\s+/g, " ").slice(0, 24);
      out.small.push(name(el) + " " + Math.round(r.width) + "x" + Math.round(r.height) + (label ? ' "' + label + '"' : ""));
    }
  }
  return JSON.stringify(out);
})()`;

/** Every element's tag, class and rounded box, so a layout change under 1200/1440 changes the hash. */
const FINGERPRINT = `(() => {
  const rows = [];
  for (const el of document.body.querySelectorAll("*")) {
    const r = el.getBoundingClientRect();
    rows.push(el.tagName + "." + (typeof el.className === "string" ? el.className : "") +
      "@" + Math.round(r.x) + "," + Math.round(r.y) + "," + Math.round(r.width) + "," + Math.round(r.height));
    if (rows.length >= 8000) break;
  }
  return rows.join("\\n");
})()`;

/* ------------------------------------------------------------------ the session */

const cdp = await connect(
  await debuggerUrl(profile, {
    describe: () => `\n--- browser stderr, last 4000 chars ---\n${browserTail || "(empty)"}`,
  }),
).catch((error) => die(error.message));

const said = [];
cdp.onEvent((frame) => {
  if (frame.method === "Runtime.consoleAPICalled" && frame.params.type === "error") {
    said.push("console.error: " + frame.params.args.map((a) => a.description ?? JSON.stringify(a.value)).join(" "));
  }
  if (frame.method === "Runtime.exceptionThrown") {
    const d = frame.params.exceptionDetails;
    said.push("threw: " + (d.exception?.description ?? d.text));
  }
});

const { targetId } = await cdp.send("Target.createTarget", { url: "about:blank" });
const { sessionId } = await cdp.send("Target.attachToTarget", { targetId, flatten: true });
const send = (method, params) => cdp.send(method, params, sessionId);
await send("Runtime.enable");
await send("Page.enable");

async function evaluate(expression) {
  const result = await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true });
  if (result.exceptionDetails) {
    throw new Error(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text);
  }
  return result.result.value;
}

async function emulate(viewport, phone) {
  await send("Emulation.setDeviceMetricsOverride", {
    width: viewport.width,
    height: viewport.height,
    deviceScaleFactor: phone ? 3 : 1,
    mobile: phone,
  });
  await send("Emulation.setTouchEmulationEnabled", phone ? { enabled: true, maxTouchPoints: 5 } : { enabled: false });
}

/** Load a route and wait for its `main` to have text. Returns "ok", "boundary" or "empty". */
async function load(path) {
  said.length = 0;
  await send("Page.navigate", { url: `${origin}/preview.html?path=${encodeURIComponent(path)}` });
  const deadline = Date.now() + READY_TIMEOUT;
  for (;;) {
    await new Promise((ok) => setTimeout(ok, 150));
    // A navigation in flight can invalidate the context under the probe; that is a retry, not a verdict.
    const state = await evaluate(`({ ready: ${READY}, boundary: ${BOUNDARY} })`).catch(() => null);
    if (state?.boundary) return "boundary";
    if (state?.ready) break;
    if (Date.now() > deadline) return "empty";
  }
  // Fixtures resolve in a few ticks after first paint; let late errors and layout settle.
  await new Promise((ok) => setTimeout(ok, 500));
  return (await evaluate(BOUNDARY).catch(() => false)) ? "boundary" : "ok";
}

/* ------------------------------------------------------------------ phone check */

async function phoneCheck() {
  const findings = []; // { viewport, route, tier, enforced, kind, detail }
  let routesRun = 0;
  for (const viewport of PHONES) {
    await emulate(viewport, true);
    const label = `${viewport.width}x${viewport.height}`;
    for (const route of routes) {
      const tier = ROUTE_TIER[route];
      const rule = TIERS[tier];
      const add = (kind, detail) =>
        findings.push({ viewport: label, route, tier, enforced: rule.enforced, kind, detail });

      const state = await load(route);
      routesRun++;

      {
        // Loud, and every page: the emulation is per target and a navigation must not have lost it.
        const probe = await evaluate(
          `JSON.stringify({ coarse: matchMedia("(pointer: coarse)").matches, w: innerWidth })`,
        ).then(JSON.parse);
        if (!probe.coarse) die(`${label}: (pointer: coarse) does not match — touch emulation did not take`);
        if (probe.w !== viewport.width) {
          die(`${label}: innerWidth is ${probe.w} — the mobile viewport did not take (no viewport meta?)`);
        }
      }

      if (state === "boundary") add("render", "the error boundary is showing (\"Something went wrong\")");
      if (state === "empty") add("render", `main had no text after ${READY_TIMEOUT / 1000}s`);
      for (const line of said.slice(0, 5)) add("console", line.split("\n")[0].slice(0, 200));
      if (state !== "ok") continue;

      const m = JSON.parse(await evaluate(MEASURE));
      const overflowing = rule.overflow === "body" ? m.bodyWidth > m.innerWidth : m.docWidth > m.innerWidth || m.bodyWidth > m.innerWidth;
      if (overflowing) {
        const width = rule.overflow === "body" ? m.bodyWidth : Math.max(m.docWidth, m.bodyWidth);
        add("overflow", `scrollWidth ${width} > ${m.innerWidth}` + (m.wide.length ? "; first: " + m.wide.join(" | ") : ""));
      }
      if (rule.targets && m.small.length > 0) {
        add("targets", `${m.small.length} under ${MIN_TARGET}px: ` + m.small.slice(0, 8).join(" | "));
      }
    }
  }

  const counted = findings.filter((f) => f.enforced);
  const advisory = findings.filter((f) => !f.enforced);
  console.log(`phone-check: ${routesRun} route renders (${routes.length} routes x ${PHONES.length} viewports)\n`);
  for (const f of counted) {
    console.log(`FAIL ${f.viewport} ${f.route} [tier ${f.tier}] ${f.kind} — ${f.detail}`);
  }
  for (const f of advisory) {
    console.log(`note ${f.viewport} ${f.route} [not enforced] ${f.kind} — ${f.detail}`);
  }
  console.log(
    `\nphone-check: ${counted.length} finding(s)` +
      (advisory.length ? `, ${advisory.length} not enforced (Operation)` : "") +
      (flags.has("--report") ? " — --report, not failing." : "."),
  );
  return counted.length > 0 && !flags.has("--report") ? 1 : 0;
}

/* ------------------------------------------------------------------ desktop guard */

async function desktopCheck() {
  const now = {};
  for (const viewport of DESKTOPS) {
    await emulate(viewport, false);
    const label = `${viewport.width}x${viewport.height}`;
    for (const route of routes) {
      const state = await load(route);
      if (state !== "ok") {
        now[`${label} ${route}`] = "unrendered:" + state;
        continue;
      }
      const rows = await evaluate(FINGERPRINT);
      now[`${label} ${route}`] = createHash("sha256").update(rows).digest("hex").slice(0, 16);
    }
  }

  if (!existsSync(BASELINE_FILE) || flags.has("--update-baseline")) {
    await mkdir(BASELINE_DIR, { recursive: true });
    // Merge, so a run over a few routes does not erase the rest of the baseline.
    const kept = existsSync(BASELINE_FILE) && flags.has("--update-baseline") ? JSON.parse(readFileSync(BASELINE_FILE, "utf8")) : {};
    await writeFile(BASELINE_FILE, JSON.stringify({ ...kept, ...now }, null, 2) + "\n");
    console.log(`phone-check: desktop baseline written to ${BASELINE_FILE} (${Object.keys(now).length} entries). Nothing to compare yet.`);
    return 0;
  }

  const baseline = JSON.parse(readFileSync(BASELINE_FILE, "utf8"));
  let changed = 0;
  for (const [key, hash] of Object.entries(now)) {
    if (!(key in baseline)) {
      console.log(`new  ${key} — not in the baseline`);
    } else if (baseline[key] !== hash) {
      console.log(`DIFF ${key} — layout hash ${baseline[key]} -> ${hash}`);
      changed++;
    }
  }
  console.log(
    `\nphone-check: desktop ${changed === 0 ? "unchanged" : changed + " route render(s) changed"} against ${BASELINE_FILE}.` +
      (changed ? "\n  If the change is intended, re-run with --update-baseline." : ""),
  );
  return changed > 0 && !flags.has("--report") ? 1 : 0;
}

/* ------------------------------------------------------------------ run */

let code;
try {
  code = flags.has("--desktop") ? await desktopCheck() : await phoneCheck();
} catch (error) {
  console.error("phone-check: harness failure — " + (error?.stack ?? error));
  code = 2;
}
try {
  cdp.close();
  server.close();
} catch {
  /* the exit handler removes the browser and its profile either way */
}
process.exit(code);
