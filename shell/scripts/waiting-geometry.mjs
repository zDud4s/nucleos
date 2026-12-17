/**
 * Measures the Waiting action bar: the three slots and Skip must be the same size, in the same place,
 * for every item, at every width the CSS has a breakpoint for.
 *
 *   node scripts/waiting-geometry.mjs [--url <http://host:port>] [--out <dir>]
 *
 * Expected (spec §S2.4, `--wp-slot`): slot 142x42 at 1440, 118x42 at 1100, 112x42 at 1000. A label
 * never changes a slot; the "Proposed" pill takes no room; the bar's box does not move between items.
 * Exit code 1 on any drift. Based on screens.mjs (same preview server, same CDP wiring); the report
 * goes under the dev scratch dir, never into the repo.
 */

import { spawn } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { mkdir, mkdtemp, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { ownUntilExit } from "../../scripts/leave-nothing-behind.mjs";

/** Bump when the expectations or the report shape change, so two reports are comparable. */
const VERSION = 1;
const SHELL = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const ROOT = resolve(SHELL, "..");
const DEV_PORT = 1431;
const WIDTHS = [
  { width: 1440, slot: 142 },
  { width: 1100, slot: 118 },
  { width: 1000, slot: 112 },
];
const HEIGHT = 900;
const SLOT_H = 42;

const option = (name, fallback) => {
  const at = process.argv.indexOf("--" + name);
  return at === -1 ? fallback : (process.argv[at + 1] ?? fallback);
};
const die = (why) => {
  console.error("waiting-geometry: " + why);
  process.exit(1);
};

const devHome = process.env.NUCLEOS_DEV_HOME ?? "C:\\nucleos-dev";
const OUT = resolve(option("out", join(devHome, "scratch", "waiting-geometry")));
if (resolve(OUT).toLowerCase().startsWith(resolve(ROOT).toLowerCase() + "\\")) die("refusing to write into the repo: " + OUT);

const browser = [
  "C:/Program Files/Google/Chrome/Application/chrome.exe",
  "C:/Program Files (x86)/Google/Chrome/Application/chrome.exe",
  "C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe",
  "C:/Program Files/Microsoft/Edge/Application/msedge.exe",
].find((p) => existsSync(p));
if (browser === undefined) die("no Chromium found");

async function answers(url) {
  try {
    const r = await fetch(url + "/preview.html", { signal: AbortSignal.timeout(3000) });
    return r.ok && (await r.text()).includes("preview/main");
  } catch {
    return false;
  }
}

let origin = option("url");
if (origin === undefined) {
  origin = `http://127.0.0.1:${DEV_PORT}`;
  if (!(await answers(origin))) {
    const scratch = await mkdtemp(join(tmpdir(), "nucleos-wg-vite-"));
    const vite = spawn(
      process.execPath,
      [join(SHELL, "node_modules/vite/bin/vite.js"), "--config", "preview.vite.config.mjs", "--port", String(DEV_PORT), "--strictPort", "--host", "127.0.0.1"],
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
} else if (!(await answers(origin))) die(origin + " does not serve preview.html");

const profile = await mkdtemp(join(tmpdir(), "nucleos-wg-"));
const chromium = spawn(browser, [
  "--headless=new",
  "--remote-debugging-port=0",
  `--user-data-dir=${profile}`,
  "--no-first-run",
  "--no-default-browser-check",
  "--disable-gpu",
  "--font-render-hinting=none",
  "about:blank",
]);
ownUntilExit(chromium, profile);

async function debuggerUrl() {
  const portFile = join(profile, "DevToolsActivePort");
  for (let i = 0; i < 120; i++) {
    if (existsSync(portFile)) {
      try {
        const [port] = readFileSync(portFile, "utf8").split("\n");
        return (await (await fetch(`http://127.0.0.1:${port.trim()}/json/version`)).json()).webSocketDebuggerUrl;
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
socket.onmessage = (m) => {
  const f = JSON.parse(m.data);
  if (f.id !== undefined) {
    pending.get(f.id)?.(f);
    pending.delete(f.id);
  }
};
const send = (method, params = {}, sessionId) =>
  new Promise((ok, no) => {
    const id = ++nextId;
    pending.set(id, (f) => (f.error ? no(new Error(method + ": " + JSON.stringify(f.error))) : ok(f.result)));
    socket.send(JSON.stringify({ id, method, params, sessionId }));
  });
const sleep = (ms) => new Promise((ok) => setTimeout(ok, ms));

const { targetId } = await send("Target.createTarget", { url: "about:blank" });
const { sessionId } = await send("Target.attachToTarget", { targetId, flatten: true });
for (const d of ["Runtime", "Page"]) await send(d + ".enable", {}, sessionId);
await send("Emulation.setEmulatedMedia", { features: [{ name: "prefers-reduced-motion", value: "reduce" }] }, sessionId);

async function evaluate(expression) {
  const r = await send("Runtime.evaluate", { expression, awaitPromise: true, returnByValue: true }, sessionId);
  if (r.exceptionDetails) throw new Error(r.exceptionDetails.exception?.description ?? r.exceptionDetails.text);
  return r.result.value;
}
async function until(what, test, ms = 60_000) {
  const end = Date.now() + ms;
  while (!(await test().catch(() => false))) {
    if (Date.now() > end) throw new Error("never settled: " + what);
    await sleep(100);
  }
}

/** Every row in turn: select it, then read the bar's box, each slot's box, Skip's box and the pill's. */
const MEASURE = `(async () => {
  const box = (el) => { if (!el) return null; const r = el.getBoundingClientRect(); return { x: Math.round(r.x * 10) / 10, y: Math.round(r.y * 10) / 10, w: Math.round(r.width * 10) / 10, h: Math.round(r.height * 10) / 10 }; };
  const rows = Array.from(document.querySelectorAll('.wp-list [data-id]'));
  const out = [];
  for (const row of rows) {
    row.click();
    await new Promise((ok) => requestAnimationFrame(() => requestAnimationFrame(ok)));
    const bar = document.querySelector('.wp-actions');
    if (!bar) continue;
    out.push({
      id: row.dataset.id,
      bar: box(bar),
      slots: Array.from(bar.querySelectorAll('.wp-slot')).map(box),
      buttons: Array.from(bar.querySelectorAll('.wp-slot button')).map(box),
      skip: box(bar.querySelector('.ui-button-quiet')),
      prop: box(bar.querySelector('.wp-prop')),
      overflow: Array.from(bar.querySelectorAll('.wp-slot button')).some((b) => b.scrollWidth > b.clientWidth + 1 && getComputedStyle(b.querySelector('.wp-slot-label') ?? b).textOverflow !== 'ellipsis'),
    });
  }
  return out;
})()`;

const problems = [];
const report = { version: VERSION, at: new Date().toISOString(), widths: [] };
const same = (a, b) => JSON.stringify(a) === JSON.stringify(b);

for (const { width, slot } of WIDTHS) {
  await send("Emulation.setDeviceMetricsOverride", { width, height: HEIGHT, deviceScaleFactor: 1, mobile: false }, sessionId);
  await send("Page.navigate", { url: `${origin}/preview.html?path=${encodeURIComponent("/waiting")}` }, sessionId);
  await until("page ready", () => evaluate("window.__preview?.ready === true"));
  await until("rows", () => evaluate("document.querySelectorAll('.wp-list [data-id]').length > 0"));
  const items = await evaluate(MEASURE);
  if (items.length === 0) {
    problems.push(`${width}: no item showed an action bar`);
    continue;
  }
  const first = items[0];
  for (const it of items) {
    if (it.slots.length !== 3) problems.push(`${width} ${it.id}: ${it.slots.length} slots, want 3`);
    for (const [n, s] of it.slots.entries()) {
      if (Math.abs(s.w - slot) > 0.5 || Math.abs(s.h - SLOT_H) > 0.5) problems.push(`${width} ${it.id}: slot ${n} is ${s.w}x${s.h}, want ${slot}x${SLOT_H}`);
    }
    for (const [n, b] of it.buttons.entries()) {
      if (Math.abs(b.w - slot) > 0.5) problems.push(`${width} ${it.id}: button ${n} is ${b.w} wide, want ${slot}`);
    }
    if (!same(it.slots, first.slots)) problems.push(`${width} ${it.id}: slots moved against ${first.id}`);
    if (!same(it.bar, first.bar)) problems.push(`${width} ${it.id}: the bar's box moved against ${first.id}`);
    if (!same(it.skip, first.skip)) problems.push(`${width} ${it.id}: Skip moved against ${first.id}`);
    if (it.overflow) problems.push(`${width} ${it.id}: a label overflows without an ellipsis`);
    if (it.prop && (it.prop.y >= it.slots[0].y + 1 && it.prop.y > it.slots[0].y + SLOT_H)) problems.push(`${width} ${it.id}: the pill sits outside its slot`);
  }
  report.widths.push({ width, expected: { slot, height: SLOT_H }, items });
  console.log(`waiting-geometry: ${width}px, ${items.length} items, slot ${first.slots[0].w}x${first.slots[0].h}`);
}

await mkdir(OUT, { recursive: true });
const file = join(OUT, `geometry-v${VERSION}.json`);
await writeFile(file, JSON.stringify({ ...report, problems }, null, 2));
console.log("waiting-geometry: report " + file);
socket.close();
if (problems.length > 0) {
  for (const p of problems) console.error("  drift: " + p);
  process.exit(1);
}
console.log("waiting-geometry: ok");
process.exit(0);
