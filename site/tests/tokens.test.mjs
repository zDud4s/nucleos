import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const siteRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const css = readFileSync(join(siteRoot, "src", "styles", "theme.css"), "utf8");
const code = css.replace(/\/\*[\s\S]*?\*\//g, "");

test("theme.css imports the shell token file, not a copy", () => {
  assert.match(code, /@import\s+["']\.\.\/\.\.\/\.\.\/shell\/src\/tokens\.css["']/);
});

test("theme.css imports the shell font file", () => {
  assert.match(code, /@import\s+["']\.\.\/\.\.\/\.\.\/shell\/src\/fonts\.css["']/);
});

test("theme.css carries no colour or font-size literal of its own", () => {
  assert.deepEqual(code.match(/#[0-9a-fA-F]{3,8}\b/g) ?? [], []);
  assert.deepEqual(code.match(/\b(?:rgba?|hsla?|oklch|oklab)\(/g) ?? [], []);
  assert.deepEqual(code.match(/font-size:\s*[\d.]+(?:px|rem|em)/g) ?? [], []);
});

test("every --sl-* assignment takes its value from a token", () => {
  const assigns = [...code.matchAll(/(--sl-[\w-]+)\s*:\s*([^;}]+)[;}]/g)];
  assert.ok(assigns.length > 10, "the mapping is not empty");
  const bad = assigns.filter(([, , value]) => !/^var\(--[\w-]+\)$/.test(value.trim())).map((m) => m[1]);
  assert.deepEqual(bad, []);
});

test("dark is the base and light the override", () => {
  assert.match(code, /:root\[data-theme="light"\]/);
});
