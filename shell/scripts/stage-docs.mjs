// Stages the built docs site (../site/dist) into a shell build output as `<outDir>/docs/`.
// Runs after Vite, which empties its outDir. Fail-open: no site build means no docs and exit 0.
import { cpSync, existsSync, mkdirSync, rmSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));

export function stageDocs({ siteDist, outDir, copy = cpSync }) {
  const target = resolve(outDir, "docs");
  // A stale copy must never outlive the site it came from, nor keep a marker.
  rmSync(target, { recursive: true, force: true });
  if (!existsSync(resolve(siteDist, "index.html"))) return false;
  try {
    mkdirSync(target, { recursive: true });
    copy(siteDist, target, { recursive: true });
    writeFileSync(resolve(target, "bundled.json"), JSON.stringify({ docs: 1 }));
  } catch (e) {
    // A half-copied tree must not ship as if it were the docs.
    rmSync(target, { recursive: true, force: true });
    throw e;
  }
  return true;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const name = process.argv[2];
  if (!name) {
    console.error("stage-docs: usage: stage-docs.mjs <outDirName>");
    process.exit(0);
  }
  try {
    const ok = stageDocs({ siteDist: resolve(here, "../../site/dist"), outDir: resolve(here, "..", name) });
    if (!ok) console.error("stage-docs: no site build, shell ships without docs");
  } catch (e) {
    console.error(`stage-docs: failed (${e?.message ?? e}), shell ships without docs`);
  }
}
