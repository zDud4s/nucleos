import assert from "node:assert/strict";
import { existsSync, readFileSync, readdirSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

// The shell's `reserved-cyan.test.ts` for the docs site: DESIGN.md section 2 reserves `--accent`
// for links, the wordmark and the current location. A new use needs an entry here with a reason.
const siteRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

const ALLOWED = new Map([
  ["chrome.css:.sl-markdown-content a:not(:where(.not-content *))", "body links: the accent's one job"],
  ["chrome.css:.nav-brand .site-title", "the wordmark is the product's identity"],
  ["chrome.css:.nav a[aria-current=\"page\"]", "the sidebar's current row: where you are is identity"],
  ["chrome.css:.right-sidebar a[aria-current=\"true\"]", "the table of contents' current heading: where you are"],
]);

const USE = /var\(--accent(?:-quiet|-ink)?\b|(?<![\w-])text-accent\b/;

function files(dir, ext) {
  if (!existsSync(dir)) return [];
  return readdirSync(dir, { recursive: true, withFileTypes: true })
    .filter((e) => e.isFile() && ext.some((x) => e.name.endsWith(x)))
    .map((e) => join(e.parentPath, e.name));
}

function rules(css) {
  const code = css.replace(/\/\*[\s\S]*?\*\//g, "").replace(/^\s*@import[^;]*;/gm, "");
  return [...code.matchAll(/([^{}]+)\{([^{}]*)\}/g)].map((m) => ({
    selector: m[1].trim().replace(/\s+/g, " "),
    body: m[2],
  }));
}

function scan() {
  const found = new Set();
  const loose = [];
  for (const file of files(join(siteRoot, "src"), [".css", ".astro"]).concat(files(join(siteRoot, "public"), [".css"]))) {
    const text = readFileSync(file, "utf8");
    let css = text;
    if (file.endsWith(".astro")) {
      const styles = [...text.matchAll(/<style\b[^>]*>([\s\S]*?)<\/style>/g)].map((m) => m[1]);
      css = styles.join("\n");
      const markup = text.replace(/<style\b[\s\S]*?<\/style>/g, "");
      if (USE.test(markup)) loose.push(`${basename(file)}: accent in markup`);
    }
    for (const r of rules(css)) if (USE.test(r.body)) found.add(`${basename(file)}:${r.selector}`);
  }
  return { found, loose };
}

test("cyan appears only where DESIGN.md allows it", () => {
  const { found, loose } = scan();
  assert.deepEqual(loose, []);
  assert.deepEqual([...found].filter((k) => !ALLOWED.has(k)), []);
});

test("every allowed entry still matches a real rule", () => {
  const { found } = scan();
  assert.deepEqual([...ALLOWED.keys()].filter((k) => !found.has(k)), []);
});
