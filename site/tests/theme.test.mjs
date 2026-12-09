import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import vm from "node:vm";

const siteRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");
const source = readFileSync(join(siteRoot, "public", "theme.js"), "utf8");

function run(search, prefersLight, store = new Map()) {
  const documentElement = { dataset: {} };
  const sandbox = {
    document: { documentElement },
    location: { search },
    sessionStorage: { getItem: (k) => store.get(k) ?? null, setItem: (k, v) => store.set(k, String(v)) },
    matchMedia: (q) => ({ matches: q === "(prefers-color-scheme: light)" && prefersLight }),
  };
  vm.runInNewContext(source, sandbox);
  return documentElement.dataset;
}

test("?theme=light and ?theme=dark win over the system preference", () => {
  assert.equal(run("?theme=light", false).theme, "light");
  assert.equal(run("?theme=dark", true).theme, "dark");
  assert.equal(run("?a=1&theme=light", false).theme, "light");
});

test("an unknown or missing value follows prefers-color-scheme", () => {
  assert.equal(run("?theme=x", true).theme, "light");
  assert.equal(run("?theme=x", false).theme, "dark");
  assert.equal(run("", true).theme, "light");
  assert.equal(run("", false).theme, "dark");
  assert.equal(run("?notheme=light", false).theme, "dark");
});

test("the asked theme survives navigation through sessionStorage", () => {
  const store = new Map();
  assert.equal(run("?theme=light", false, store).theme, "light");
  assert.equal(run("", false, store).theme, "light");
  assert.equal(run("?theme=dark", true, store).theme, "dark");
  assert.equal(run("", true, store).theme, "dark");
});

test("precedence is URL param, then the stored value, then prefers-color-scheme", () => {
  const stored = () => new Map([["nucleos-docs-theme", "light"]]);
  assert.equal(run("?theme=dark", false, stored()).theme, "dark");
  assert.equal(run("", false, stored()).theme, "light");
  assert.equal(run("", false, new Map([["nucleos-docs-theme", "junk"]])).theme, "dark");
  assert.equal(run("", true, new Map()).theme, "light");
});

test("it sets only data-theme and uses no shared storage", () => {
  assert.deepEqual(Object.keys(run("?theme=light", false)), ["theme"]);
  assert.doesNotMatch(source, /localStorage|document\.cookie/);
});
