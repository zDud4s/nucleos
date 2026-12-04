import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { existsSync } from "node:fs";
import path from "node:path";
import { after, before, test } from "node:test";
import { fileURLToPath } from "node:url";
import { entries } from "../src/manifest.mjs";
import { buildOnce, cleanup } from "./build.mjs";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");
const git = (...args) => execFileSync("git", args, { cwd: repoRoot, encoding: "utf8" });

test("every manifest source exists and is tracked", () => {
  const tracked = new Set(git("ls-files").split("\n"));
  for (const e of entries) {
    assert.ok(existsSync(path.join(repoRoot, e.source)), `${e.source} missing`);
    assert.ok(tracked.has(e.source), `${e.source} is not tracked`);
  }
});

test("no source comes from local-only material", () => {
  for (const e of entries) assert.doesNotMatch(e.source, /^docs\/(plans|specs|spikes|notes)\//);
});

test("ids are unique and sit under use/ or develop/", () => {
  const ids = entries.map((e) => e.id);
  assert.equal(new Set(ids).size, ids.length);
  for (const e of entries) {
    assert.match(e.id, /^(use|develop)\//);
    assert.equal(e.id.split("/")[0], e.section);
  }
});

test("the section index pages are not ignored by git", () => {
  for (const f of ["docs/index.md", "docs/use/index.md", "docs/develop/index.md"]) {
    assert.ok(existsSync(path.join(repoRoot, f)), `${f} missing`);
    let ignored = true;
    try {
      git("check-ignore", "-q", f);
    } catch {
      ignored = false;
    }
    assert.equal(ignored, false, `${f} is gitignored`);
  }
});

let out;
before(() => {
  out = buildOnce();
});
after(() => out && cleanup(out));

test("the built site has a page per manifest id and the two index pages", () => {
  for (const id of [...entries.map((e) => e.id), "use", "develop", "."]) {
    assert.ok(existsSync(path.join(out, id, "index.html")), `no page for ${id}`);
  }
});
