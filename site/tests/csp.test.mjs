import assert from "node:assert/strict";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { before, test } from "node:test";
import { buildOnce, walk } from "./build.mjs";

let out;
let pages;

before(() => {
  out = buildOnce();
  pages = walk(out, ".html").map((p) => [p, readFileSync(p, "utf8")]);
});

test("the build has a root page", () => {
  assert.ok(existsSync(join(out, "index.html")));
  assert.ok(pages.length > 1);
});

test("no inline script without src (JSON data excepted)", () => {
  const bad = [];
  for (const [p, html] of pages) {
    for (const m of html.matchAll(/<script\b([^>]*)>/gi)) {
      const attrs = m[1];
      if (/\bsrc=/.test(attrs)) continue;
      if (/type="application\/(ld\+)?json"/.test(attrs)) continue;
      bad.push(p);
    }
  }
  assert.deepEqual(bad, []);
});

test("no <style>, style= or on*= attribute", () => {
  const bad = [];
  for (const [p, html] of pages) {
    if (/<style\b/i.test(html)) bad.push(`${p}: <style>`);
    if (/\sstyle="/i.test(html)) bad.push(`${p}: style=`);
    if (/\son[a-z]+="/i.test(html)) bad.push(`${p}: on*=`);
  }
  assert.deepEqual(bad, []);
});

test("every stylesheet and script URL is under /docs/", () => {
  const bad = [];
  for (const [p, html] of pages) {
    for (const m of html.matchAll(/<link\b[^>]*>/gi)) {
      if (!/rel="stylesheet"/.test(m[0])) continue;
      const href = /href="([^"]*)"/.exec(m[0])?.[1] ?? "";
      if (!href.startsWith("/docs/")) bad.push(`${p}: ${href}`);
    }
    for (const m of html.matchAll(/<script\b[^>]*\bsrc="([^"]*)"/gi)) {
      if (!m[1].startsWith("/docs/")) bad.push(`${p}: ${m[1]}`);
    }
  }
  assert.deepEqual(bad, []);
});

test("both sidebar sections are present", () => {
  const html = readFileSync(join(out, "index.html"), "utf8");
  assert.match(html, />\s*Use\s*</);
  assert.match(html, />\s*Develop\s*</);
});
