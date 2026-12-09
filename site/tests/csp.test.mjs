import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { after, before, test } from "node:test";
import { buildOnce, cleanup, walk } from "./build.mjs";

let out;
let pages;

// The only inline `style=` values the build may carry before `externalize-inline` moves them to
// `_inline/styles.css`. Each entry names the Starlight source that emits it; a new source makes
// the allow-list test fail so it gets looked at instead of silently rewritten.
const ALLOWED_STYLE_SOURCES = [
  { source: "Icon (--sl-icon-size)", css: /^--sl-icon-size: [\d.]+(em|rem)$/ },
  { source: "Search dialog", css: /^padding: 0$/ },
  { source: "Select (--sl-select-width)", css: /^--sl-select-width: [\d.]+em$/ },
  { source: "Sidebar depth (--depth)", css: /^--depth: \d+$/ },
  { source: "code block colours (--0/--1)", css: /^--0:#[0-9a-fA-F]{6};--1:#[0-9a-fA-F]{6}$/ },
];

const TAG = /<([a-zA-Z][\w:-]*)((?:\s+[^\s"'<>\/=]+(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s"'=<>`]+))?)*)\s*\/?>/g;
const ATTR = /([^\s"'<>\/=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g;

function tags(html) {
  // Script bodies are not markup; the script tags themselves are still reported.
  const withoutBodies = html.replace(/(<script\b[^>]*>)[\s\S]*?(<\/script>)/gi, "$1$2");
  return [...withoutBodies.matchAll(TAG)].map((m) => ({
    name: m[1].toLowerCase(),
    attrs: [...m[2].matchAll(ATTR)].map((a) => ({
      name: a[1].toLowerCase(),
      value: a[2] ?? a[3] ?? a[4] ?? null,
    })),
  }));
}

const attr = (tag, name) => tag.attrs.find((a) => a.name === name)?.value;
const has = (tag, name) => tag.attrs.some((a) => a.name === name);

before(() => {
  out = buildOnce();
  pages = walk(out, ".html").map((p) => [p, readFileSync(p, "utf8")]);
});

after(() => cleanup(out));

test("the build has a root page", () => {
  assert.ok(existsSync(join(out, "index.html")));
  assert.ok(pages.length > 1);
});

test("no inline script without src (JSON data excepted)", () => {
  const bad = [];
  for (const [p, html] of pages) {
    for (const t of tags(html)) {
      if (t.name !== "script" || has(t, "src")) continue;
      if (/^(application\/(ld\+)?json|importmap|speculationrules)$/i.test(attr(t, "type") ?? "")) continue;
      bad.push(p);
    }
  }
  assert.deepEqual(bad, []);
});

test("no <style>, style= or on*= attribute in any quoting", () => {
  const bad = [];
  for (const [p, html] of pages) {
    if (/<style\b/i.test(html)) bad.push(`${p}: <style>`);
    for (const t of tags(html)) {
      if (has(t, "style")) bad.push(`${p}: <${t.name} style>`);
      for (const a of t.attrs) if (/^on[a-z]+$/.test(a.name)) bad.push(`${p}: <${t.name} ${a.name}>`);
    }
  }
  assert.deepEqual(bad, []);
});

test("no javascript: URL and no meta refresh", () => {
  const bad = [];
  for (const [p, html] of pages) {
    for (const t of tags(html)) {
      for (const a of t.attrs) {
        if (/^\s*javascript:/i.test(a.value ?? "")) bad.push(`${p}: <${t.name} ${a.name}>`);
      }
      if (t.name === "meta" && /^refresh$/i.test(attr(t, "http-equiv") ?? "")) bad.push(`${p}: meta refresh`);
    }
  }
  assert.deepEqual(bad, []);
});

test("every stylesheet and script URL is under /docs/", () => {
  const bad = [];
  for (const [p, html] of pages) {
    for (const t of tags(html)) {
      if (t.name === "link" && /(^|\s)stylesheet(\s|$)/i.test(attr(t, "rel") ?? "")) {
        const href = attr(t, "href") ?? "";
        if (!href.startsWith("/docs/")) bad.push(`${p}: ${href}`);
      }
      if (t.name === "script" && has(t, "src")) {
        const src = attr(t, "src") ?? "";
        if (!src.startsWith("/docs/")) bad.push(`${p}: ${src}`);
      }
    }
  }
  assert.deepEqual(bad, []);
});

test("rewritten inline styles come only from known Starlight sources", () => {
  const sheet = readFileSync(join(out, "_inline", "styles.css"), "utf8");
  const rules = [...sheet.matchAll(/^\[data-s="([0-9a-f]{12})"\]\[data-s="\1"\]\{(.*)\}$/gm)];
  const unknown = rules
    .map((m) => m[2])
    .filter((css) => !ALLOWED_STYLE_SOURCES.some((s) => s.css.test(css)));
  assert.deepEqual(unknown, []);

  const known = new Set(rules.map((m) => m[1]));
  const used = new Set();
  for (const [, html] of pages) {
    for (const t of tags(html)) {
      const id = attr(t, "data-s");
      if (id !== undefined) used.add(id);
    }
  }
  assert.ok(used.size > 0);
  assert.deepEqual([...used].filter((id) => !known.has(id)), []);
});

test("a hidden-until-script element stays hidden by default and is revealed by script", () => {
  const sheet = readFileSync(join(out, "_inline", "styles.css"), "utf8");
  assert.match(sheet, /\[data-js-show\]\[data-js-show\]\{display:none\}/);
  const html = readFileSync(join(out, "index.html"), "utf8");
  assert.ok(tags(html).some((t) => has(t, "data-js-show")));
  assert.ok(tags(html).some((t) => t.name === "script" && attr(t, "src") === "/docs/_inline/reveal.js"));
});

test("script attributes are preserved when externalized", () => {
  const html = readFileSync(join(out, "index.html"), "utf8");
  const moved = tags(html).filter((t) => t.name === "script" && /^\/docs\/_inline\/[0-9a-f]{12}\.js$/.test(attr(t, "src") ?? ""));
  assert.ok(moved.length > 0);
});

test("both sidebar group labels are present on the label element", () => {
  const html = readFileSync(join(out, "index.html"), "utf8");
  const labels = [...html.matchAll(/<span class="large"[^>]*>([^<]*)<\/span>/g)].map((m) => m[1].trim());
  assert.ok(labels.includes("Use"), `labels: ${labels}`);
  assert.ok(labels.includes("Develop"), `labels: ${labels}`);
});

test("every page loads /docs/theme.js synchronously in the head, before any stylesheet", () => {
  const bad = [];
  for (const [p, html] of pages) {
    const head = html.slice(0, html.indexOf("</head>"));
    const tag = head.match(/<script\b[^>]*\bsrc="\/docs\/theme\.js"[^>]*>/);
    if (!tag || /\b(async|defer|type="module")/.test(tag[0])) bad.push(`${p}: missing or deferred`);
    else if (head.indexOf("rel=\"stylesheet\"") !== -1 && head.indexOf(tag[0]) > head.indexOf("rel=\"stylesheet\"")) {
      bad.push(`${p}: after a stylesheet`);
    }
  }
  assert.deepEqual(bad, []);
});

test("Starlight's own theme persistence is gone, so the URL parameter is the only input", () => {
  assert.ok(readFileSync(join(out, "theme.js"), "utf8").length > 0);
  const bad = pages.filter(([, html]) => html.includes("starlight-theme")).map(([p]) => p);
  assert.deepEqual(bad, []);
  const scripts = walk(join(out, "_inline"), ".js").filter((f) => readFileSync(f, "utf8").includes("starlight-theme"));
  assert.deepEqual(scripts, []);
});

// A selector in chrome.css that names a class the build never emits, or names it in the wrong
// order (a descendant before its ancestor in document order), styles nothing. This is the guard
// against dead selectors; it shares this file's single build because parallel builds collide.
test("every class chain in chrome.css selectors occurs, ancestor first, in a built page", () => {
  const css = readFileSync(join(import.meta.dirname, "..", "src", "styles", "chrome.css"), "utf8")
    .replace(/\/\*[\s\S]*?\*\//g, "");
  const selectors = [...css.matchAll(/([^{}]+)\{[^{}]*\}/g)].flatMap((m) => m[1].split(","));
  const chains = selectors
    .map((s) => {
      let flat = s;
      while (/\([^()]*\)/.test(flat)) flat = flat.replace(/\([^()]*\)/g, "");
      return [...flat.replace(/\[[^\]]*\]/g, "").matchAll(/\.([\w-]+)/g)].map((m) => m[1]);
    })
    .filter((c) => c.length > 0);
  assert.ok(chains.length > 5);

  const orders = pages.map(([, html]) =>
    [...html.matchAll(/\bclass="([^"]*)"/g)].map((m) => new Set(m[1].split(/\s+/))),
  );
  const dead = [];
  for (const chain of chains) {
    const ok = orders.some((els) => {
      let at = 0;
      for (const cls of chain) {
        const i = els.findIndex((set, k) => k >= at && set.has(cls));
        if (i === -1) return false;
        at = i;
      }
      return true;
    });
    if (!ok) dead.push("." + chain.join(" ."));
  }
  assert.deepEqual(dead, []);
});
