import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, writeFileSync, existsSync, readFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { stageDocs } from "./stage-docs.mjs";

function fixture() {
  const root = mkdtempSync(join(tmpdir(), "stage-docs-"));
  const siteDist = join(root, "site-dist");
  const outDir = join(root, "out");
  mkdirSync(join(siteDist, "x"), { recursive: true });
  mkdirSync(join(siteDist, "_astro"), { recursive: true });
  writeFileSync(join(siteDist, "index.html"), "ROOT");
  writeFileSync(join(siteDist, "x", "index.html"), "X");
  writeFileSync(join(siteDist, "_astro", "a.css"), "a{}");
  mkdirSync(outDir, { recursive: true });
  writeFileSync(join(outDir, "index.html"), "SHELL");
  return { root, siteDist, outDir };
}

test("copies the site and writes the marker", () => {
  const { siteDist, outDir } = fixture();
  assert.equal(stageDocs({ siteDist, outDir }), true);
  assert.ok(existsSync(join(outDir, "docs", "index.html")));
  assert.ok(existsSync(join(outDir, "docs", "x", "index.html")));
  assert.ok(existsSync(join(outDir, "docs", "_astro", "a.css")));
  assert.deepEqual(JSON.parse(readFileSync(join(outDir, "docs", "bundled.json"), "utf8")), { docs: 1 });
  assert.equal(readFileSync(join(outDir, "index.html"), "utf8"), "SHELL");
});

test("a second run leaves no stale file", () => {
  const { siteDist, outDir } = fixture();
  stageDocs({ siteDist, outDir });
  rmSync(join(siteDist, "x"), { recursive: true });
  writeFileSync(join(siteDist, "y.html"), "Y");
  stageDocs({ siteDist, outDir });
  assert.ok(!existsSync(join(outDir, "docs", "x")));
  assert.ok(existsSync(join(outDir, "docs", "y.html")));
});

test("missing site build returns false and writes nothing", () => {
  const { root, outDir } = fixture();
  assert.equal(stageDocs({ siteDist: join(root, "nope"), outDir }), false);
  assert.ok(!existsSync(join(outDir, "docs")));
});

test("a stale docs dir is not left behind with no site build", () => {
  const { root, siteDist, outDir } = fixture();
  stageDocs({ siteDist, outDir });
  assert.equal(stageDocs({ siteDist: join(root, "nope"), outDir }), false);
  assert.ok(!existsSync(join(outDir, "docs", "bundled.json")));
});

test("a copy that fails midway leaves no partial docs dir", () => {
  const { siteDist, outDir } = fixture();
  const copy = (_from, to) => {
    writeFileSync(join(to, "index.html"), "PARTIAL");
    throw new Error("disk full");
  };
  assert.throws(() => stageDocs({ siteDist, outDir, copy }), /disk full/);
  assert.ok(!existsSync(join(outDir, "docs")));
});
