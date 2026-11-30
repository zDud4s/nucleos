import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { entries } from "../src/manifest.mjs";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");
const tracked = execFileSync("git", ["ls-files"], { cwd: repoRoot, encoding: "utf8" }).split("\n");

// Specs are private: the reader cannot open them, so no published text may point at one.
const sources = [
  ...entries.map((e) => e.source),
  ...tracked.filter((f) => /^docs\/.*\.md$/.test(f)),
  ...tracked.filter((f) => /^site\/src\/.*\.(astro|mjs|ts)$/.test(f) && !f.endsWith("manifest.mjs")),
];

const PATTERNS = [
  /§/,
  /\b\d{4}-\d{2}-\d{2}-[a-z]|\bspikes?\s+\d{4}/,
  /\bS\d+[a-z]?\b/,
  /docs\/specs|state_dir>?\/specs|\{specs\b|`specs`/,
  // "spec 2026-..", "spec B3", "spec section 6", "spec `slug`", "spec browser-volante", "night-jobs spec"
  /\bspecs?\s+(section\b|\d|`|[A-Z]\d*\b|[a-z0-9]+(-[a-z0-9]+)+)/,
  /\b[a-z0-9]+(-[a-z0-9]+)+\s+spec\b/,
  /\bspecs?\s*\)|\(\s*specs?\b/i,
  /\bSpec [A-Z]\d*\b/,
  /\b(see|the design|the owning|owner's)\s+spec\b/i,
];

// Bare decision and step tags ("D4", "F3-3", "E1", "A1-A8") name a decision in a private spec.
// Code in backticks is stripped first, so real identifiers and key names are not tags.
// shell/DESIGN.md names its own design variants and animations (B2, A1a, F2): real identifiers.
const TAG_EXEMPT = new Set(["shell/DESIGN.md"]);
const TAG = /\b[A-F]\d{1,2}[a-z]?(-[A-F]?\d{1,2}[a-z]?)?(?![\w%-]|\.\w)|\bR\d{1,2}\b/;

test("published pages carry no bare decision tag", () => {
  const hits = [];
  for (const source of sources.filter((f) => !TAG_EXEMPT.has(f))) {
    readFileSync(path.join(repoRoot, source), "utf8")
      .split("\n")
      .forEach((line, i) => {
        if (TAG.test(line.replace(/`[^`]*`/g, ""))) hits.push(`${source}:${i + 1}: ${line.trim().slice(0, 200)}`);
      });
  }
  assert.deepEqual(hits, [], `decision tags in published pages:\n${hits.join("\n")}`);
});

test("published pages carry no reference to a spec", () => {
  const hits = [];
  for (const source of sources) {
    readFileSync(path.join(repoRoot, source), "utf8")
      .split("\n")
      .forEach((line, i) => {
        if (PATTERNS.some((p) => p.test(line))) hits.push(`${source}:${i + 1}: ${line.trim()}`);
      });
  }
  assert.deepEqual(hits, [], `spec references in published pages:\n${hits.join("\n")}`);
});
