import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const siteRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const css = readFileSync(join(siteRoot, "src", "styles", "chrome.css"), "utf8").replace(/\/\*[\s\S]*?\*\//g, "");
const decls = [...css.matchAll(/([\w-]+)\s*:\s*([^;{}]+);/g)].map((m) => [m[1], m[2].trim()]);

test("the chrome rules mirror the B2 rail's properties", () => {
  assert.ok(decls.some(([p, v]) => p === "background" && v === "var(--surface-rail)"));
  assert.ok(decls.some(([p, v]) => p === "min-height" && v === "var(--hit-min)"));
  assert.match(css, /\.nav a\[aria-current="page"\]\s*\{[^}]*var\(--surface-raised\)[^}]*var\(--accent\)/);
});

test("the chrome rules reference only var(--...) tokens", () => {
  const bad = decls.filter(([, v]) => {
    const bare = v.replace(/var\(--[\w-]+\)/g, "").replace(/\b(?:calc|ease|solid|inset)\b/g, "");
    return /#[0-9a-f]{3,8}\b|\d(?:px|rem|em|%|ms|s)\b|\b(?:rgba?|hsla?)\(/i.test(bare) || /(?:^|\s)0\.\d/.test(bare);
  });
  assert.deepEqual(bad, []);
  assert.ok(decls.length > 15);
});

test("the Header wrapper does not break Starlight's centring", () => {
  assert.match(css, /\.nav-brand\s*[,{][^}]*display:\s*contents/);
  assert.match(css, /\.nav\s*,[^{}]*\{[^}]*display:\s*contents/);
});

test("body links skip .not-content like Starlight's own rule", () => {
  assert.match(css, /\.sl-markdown-content a:not\(:where\(\.not-content \*\)\)\s*\{/);
});
