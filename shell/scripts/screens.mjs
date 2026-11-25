/**
 * One PNG per screen of the shell, and a contact sheet that shows them all.
 *
 *   npm run screens [-- --only <route substring>] [--viewport 1440x900] [--theme dark|light]
 *                   [--out <dir>] [--url <http://host:port>]
 *
 * A UI-review tool, not a gate: it asserts nothing. It exists so a person or an agent can look at
 * the whole UI at once and compare before/after (two runs, two folders).
 *
 * Where things come from, none of it hand-kept:
 *  - Routes: the preview page (`src/preview/main.tsx`) mounts the REAL router and publishes
 *    `Object.keys(router.routesByPath)`. A route added to `router.tsx` shows up here untouched.
 *  - Data: the same fixture "núcleo" the preview harness uses (`src/preview/daemon.ts`). The Rust
 *    daemon is never needed. A page that has no fixture renders its empty/error state and is
 *    flagged in the sheet.
 *  - Parameters: the only list kept by hand is FIXTURE_PARAMS below, one fixture id per parametrised
 *    route. A parametrised route with no entry is not shot and is listed as skipped, so drift shows.
 *
 * Server: starts Vite's dev server on the preview config (the app's config with `invoke` aliased
 * away), or reuses one already answering on that port, or the one given with `--url`.
 * Theme: System, Light or Dark (System follows `prefers-color-scheme`); dark is its base and the default.
 * Output: never inside the repo. Default `<dev home>/scratch/ui-screens/<timestamp>/`.
 */

import { spawn } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { mkdir, mkdtemp, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { ownUntilExit } from "../../scripts/leave-nothing-behind.mjs";

const SHELL = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const ROOT = resolve(SHELL, "..");
const DEV_PORT = 1431; // 1420 is the app's own dev server, which has no fixtures behind it.

/** One fixture id per parametrised route. Anything not named here is skipped and reported. */
const FIXTURE_PARAMS = {
  "/runs/$runId": { runId: "2" },
  "/agents/$agentId": { agentId: "controller" },
  "/projects/$projectId/$view": { projectId: "alpha", view: "state" },
  "/projects/$projectId/inspect/$view": { projectId: "alpha", view: "browse" },
  "/chats/$chatId": { chatId: "c-preview" },
  "/council/$councilId": { councilId: "11" },
  "/teams/$teamId": { teamId: "financas" },
  "/team-runs/$runId": { runId: "run-live-1" },
  "/mail/$emailId": { emailId: "1" },
  "/web/pages/$pageId": { pageId: "1" },
  "/system/$view": { view: "health" },
};

/** Routes that only forward somewhere else; shooting them would duplicate the target. */
const REDIRECTS = new Set(["/learned", "/browser", "/web/sessions"]);

/* ------------------------------------------------------------------ options */

function option(name, fallback) {
  const at = process.argv.indexOf("--" + name);
  return at === -1 ? fallback : (process.argv[at + 1] ?? fallback);
}

function die(why) {
  console.error("screens: " + why);
  process.exit(1);
}

const ONLY = option("only");
const THEME = option("theme", "dark");
if (THEME !== "dark" && THEME !== "light") die("--theme is dark or light");
const [WIDTH, HEIGHT] = option("viewport", "1440x900").split("x").map(Number);
if (!(WIDTH > 0 && HEIGHT > 0)) die("--viewport is <width>x<height>, e.g. 1440x900");

const devHome = process.env.NUCLEOS_DEV_HOME ?? "C:\\nucleos-dev";
const stamp = new Date().toISOString().replace(/[:.]/g, "-").replace("T", "_").slice(0, 19);
const OUT = resolve(option("out", join(devHome, "scratch", "ui-screens", stamp)));
// Screens must never land in the repo, nor beside it in C:\Projects.
const rel = (a, b) => resolve(a).toLowerCase().startsWith(resolve(b).toLowerCase() + "\\");
if (rel(OUT, ROOT) || resolve(OUT).toLowerCase() === resolve(ROOT, "..").toLowerCase()) {
  die("refusing to write into the repo or C:\\Projects: " + OUT);
}

const BROWSERS = [
  "C:/Program Files/Google/Chrome/Application/chrome.exe",
  "C:/Program Files (x86)/Google/Chrome/Application/chrome.exe",
  "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
  "C:/Program Files/Microsoft/Edge/Application/msedge.exe",
];
const browser = BROWSERS.find((path) => existsSync(path));
if (browser === undefined) die("no Chromium found (looked for Chrome and Edge in Program Files)");

/* ------------------------------------------------------------ dev server */

async function answers(url) {
  try {
    const response = await fetch(url + "/preview.html", { signal: AbortSignal.timeout(3000) });
    return response.ok && (await response.text()).includes("preview/main");
  } catch {
    return false;
  }
}

let origin = option("url");
if (origin === undefined) {
  origin = `http://127.0.0.1:${DEV_PORT}`;
  if (await answers(origin)) {
    console.log("screens: reusing the dev server at " + origin);
  } else {
    console.log("screens: starting Vite on " + origin);
    const scratch = await mkdtemp(join(tmpdir(), "nucleos-screens-vite-"));
    const vite = spawn(
      process.execPath,
      [
        join(SHELL, "node_modules/vite/bin/vite.js"),
        "--config", "preview.vite.config.mjs",
        "--port", String(DEV_PORT), "--strictPort", "--host", "127.0.0.1",
      ],
      { cwd: SHELL, stdio: "ignore" },
    );
    ownUntilExit(vite, scratch);
    let up = false;
    for (let i = 0; i < 120 && !up; i++) {
      up = await answers(origin);
      if (!up) await new Promise((ok) => setTimeout(ok, 500));
    }
    if (!up) die("the dev server never answered at " + origin);
  }
} else if (!(await answers(origin))) {
  die(origin + " does not serve preview.html");
}

/* --------------------------------------------------------------- browser */

const profile = await mkdtemp(join(tmpdir(), "nucleos-screens-"));
const chromium = spawn(browser, [
  "--headless=new",
  "--remote-debugging-port=0",
  `--user-data-dir=${profile}`,
  "--no-first-run",
  "--no-default-browser-check",
  "--disable-gpu",
  "--font-render-hinting=none",
  `--window-size=${WIDTH},${HEIGHT}`,
  "about:blank",
]);
ownUntilExit(chromium, profile);

async function debuggerUrl() {
  const portFile = join(profile, "DevToolsActivePort");
  for (let attempt = 0; attempt < 120; attempt++) {
    if (existsSync(portFile)) {
      try {
        const [port] = readFileSync(portFile, "utf8").split("\n");
        const response = await fetch(`http://127.0.0.1:${port.trim()}/json/version`);
        return (await response.json()).webSocketDebuggerUrl;
      } catch {
        /* the port file lands a moment before the endpoint answers */
      }
    }
    await new Promise((ok) => setTimeout(ok, 250));
  }
  throw new Error("the browser never opened a debugging port");
}

const socket = new WebSocket(await debuggerUrl());
await new Promise((ok, no) => {
  socket.onopen = ok;
  socket.onerror = () => no(new Error("could not attach to the browser"));
});

let nextId = 0;
const pending = new Map();
let inflight = 0;
let lastNetwork = Date.now();
let pageErrors = [];

socket.onmessage = (message) => {
  const frame = JSON.parse(message.data);
  if (frame.id !== undefined) {
    pending.get(frame.id)?.(frame);
    pending.delete(frame.id);
    return;
  }
  switch (frame.method) {
    case "Network.requestWillBeSent":
      inflight++;
      lastNetwork = Date.now();
      break;
    case "Network.loadingFinished":
    case "Network.loadingFailed":
      inflight = Math.max(0, inflight - 1);
      lastNetwork = Date.now();
      break;
    case "Runtime.exceptionThrown": {
      const detail = frame.params.exceptionDetails;
      pageErrors.push(detail.exception?.description ?? detail.text);
      break;
    }
  }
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

const { targetId } = await send("Target.createTarget", { url: "about:blank" });
const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
for (const domain of ["Runtime", "Page", "Network"]) await send(domain + ".enable", {}, sessionId);
await send("Emulation.setDeviceMetricsOverride", { width: WIDTH, height: HEIGHT, deviceScaleFactor: 1, mobile: false }, sessionId);
await send(
  "Emulation.setEmulatedMedia",
  { features: [{ name: "prefers-color-scheme", value: THEME }, { name: "prefers-reduced-motion", value: "reduce" }] },
  sessionId,
);

async function evaluate(expression) {
  const result = await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true }, sessionId);
  if (result.exceptionDetails) {
    throw new Error(result.exceptionDetails.exception?.description ?? result.exceptionDetails.text);
  }
  return result.result.value;
}

const sleep = (ms) => new Promise((ok) => setTimeout(ok, ms));

/** Navigate and wait until the page has settled: ready flag, fonts, finite animations, quiet network. */
async function load(path, timeout) {
  pageErrors = [];
  inflight = 0;
  await send("Page.navigate", { url: `${origin}/preview.html?path=${encodeURIComponent(path)}` }, sessionId);
  const deadline = Date.now() + timeout;
  // `soft` waits give up quietly after 3s: a stray endless-ish animation must not lose the shot.
  const waitFor = async (what, test, soft = false) => {
    const until = soft ? Math.min(deadline, Date.now() + 3000) : deadline;
    while (!(await test().catch(() => false))) {
      if (Date.now() > until) {
        if (soft) return;
        throw new Error("never settled: " + what);
      }
      await sleep(100);
    }
  };
  await waitFor("page ready", () => evaluate("window.__preview?.ready === true"));
  await waitFor("fonts", () => evaluate("document.fonts.ready.then(() => document.fonts.status === 'loaded')"));
  await waitFor("animations", () =>
    evaluate(
      "document.getAnimations().every((a) => a.effect?.getComputedTiming().iterations !== Infinity ? a.playState !== 'running' : true)",
    ),
    true,
  );
  await waitFor("network", async () => inflight === 0 && Date.now() - lastNetwork > 500);
  // A canvas has no height until its layout settles: where a flow is mounted, give its nodes up to ~5s.
  const until = Date.now() + 5000;
  while (
    (await evaluate("!!document.querySelector('.react-flow') && !document.querySelector('.react-flow__node')").catch(() => false)) &&
    Date.now() < until
  ) {
    await sleep(100);
  }
  await evaluate("new Promise((ok) => requestAnimationFrame(() => requestAnimationFrame(ok)))");
}

/* ----------------------------------------------------------------- routes */

await load("/", 90_000); // the first load pays for Vite's on-demand transforms
const registered = await evaluate("window.__preview.routes");
if (!Array.isArray(registered) || registered.length === 0) die("the preview page published no routes");

const shots = [];
const skipped = [];
for (const route of [...registered].sort()) {
  if (route === "/__root__") continue;
  if (ONLY !== undefined && !route.includes(ONLY)) continue;
  if (REDIRECTS.has(route)) {
    skipped.push({ route, why: "redirect, shows its target" });
    continue;
  }
  let path = route;
  if (route.includes("$")) {
    const params = FIXTURE_PARAMS[route];
    if (params === undefined) {
      skipped.push({ route, why: "parameter with no fixture id (add one to FIXTURE_PARAMS)" });
      continue;
    }
    path = route.replace(/\$(\w+)/g, (_, name) => params[name]);
  }
  shots.push({ route, path, file: (route === "/" ? "home" : route.replace(/^\//, "").replace(/[/$]+/g, "_")) + ".png" });
}
if (shots.length === 0) die("no route matched" + (ONLY ? ` --only ${ONLY}` : ""));

await mkdir(OUT, { recursive: true });
console.log(`screens: ${shots.length} routes -> ${OUT}\n`);

for (const shot of shots) {
  try {
    await load(shot.path, 30_000);
    const body = await evaluate("document.body.innerText.trim()");
    // A render that throws is caught by the router's boundary, so nothing reaches `exceptionThrown`.
    if (body.startsWith("Something went wrong!") && body.length < 200) {
      shot.note = "page threw while rendering (error boundary)";
    } else if (pageErrors.length > 0) {
      shot.note = "page error: " + pageErrors[0].split("\n")[0];
    } else if (/not found|could not|unavailable|no .* found|failed|error/i.test(body.slice(0, 2000)) && body.length < 400) {
      shot.note = "empty or error state (little or no fixture data)";
    }
    const { data } = await send("Page.captureScreenshot", { format: "png" }, sessionId);
    await writeFile(join(OUT, shot.file), Buffer.from(data, "base64"));
  } catch (error) {
    shot.note = "failed: " + String(error.message ?? error).split("\n")[0];
    shot.file = null;
  }
  console.log("  " + (shot.note === undefined ? "ok  " : "note") + " " + shot.path + (shot.note ? "  - " + shot.note : ""));
}

/* ----------------------------------------------------------- contact sheet */

const esc = (s) => String(s).replace(/[&<>"]/g, (c) => ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;" })[c]);
const cards = shots
  .map(
    (s) => `<figure${s.note ? ' class="flag"' : ""}>
  ${s.file ? `<a href="${esc(s.file)}"><img src="${esc(s.file)}" loading="lazy" alt="${esc(s.path)}"></a>` : '<div class="none">no image</div>'}
  <figcaption><b>${esc(s.route)}</b>${s.path !== s.route ? `<br><span>${esc(s.path)}</span>` : ""}${s.note ? `<br><em>${esc(s.note)}</em>` : ""}</figcaption>
</figure>`,
  )
  .join("\n");
const skippedHtml =
  skipped.length === 0
    ? ""
    : `<h2>Skipped</h2><ul>${skipped.map((s) => `<li><b>${esc(s.route)}</b> - ${esc(s.why)}</li>`).join("")}</ul>`;
await writeFile(
  join(OUT, "index.html"),
  `<!doctype html><meta charset="utf-8"><title>Screens ${esc(stamp)}</title>
<style>
body{font:13px system-ui,sans-serif;background:#16161a;color:#ddd;margin:16px}
h1{font-size:16px}h2{font-size:14px}
main{display:grid;grid-template-columns:repeat(auto-fill,minmax(320px,1fr));gap:14px}
figure{margin:0;background:#202026;border:1px solid #333;border-radius:6px;padding:8px}
figure.flag{border-color:#c9a227}
img{width:100%;display:block;border:1px solid #333}
figcaption{margin-top:6px;word-break:break-all}figcaption span{color:#999}figcaption em{color:#e0b84a}
.none{padding:40px;text-align:center;color:#a55}
a{color:inherit}
</style>
<h1>UI screens - ${esc(stamp)} - ${WIDTH}x${HEIGHT} - ${THEME} - ${shots.length} routes</h1>
<main>
${cards}
</main>
${skippedHtml}
`,
);

console.log(`\nscreens: contact sheet ${join(OUT, "index.html")}`);
if (skipped.length > 0) {
  console.log("screens: skipped");
  for (const s of skipped) console.log(`  ${s.route} - ${s.why}`);
}
socket.close();
process.exit(0);
