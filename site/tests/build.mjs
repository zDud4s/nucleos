import { execFileSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readdirSync, rmSync, statSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const siteRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

/** Runs one build into a fresh temp outDir and returns that directory. */
export function buildOnce() {
  // Under the site, not os.tmpdir(): Astro moves assets with rename, which fails with EXDEV when
  // the temp dir is on another drive (the Windows CI runner keeps the repo on D: and temp on C:).
  const cacheDir = join(siteRoot, "node_modules", ".cache");
  mkdirSync(cacheDir, { recursive: true });
  const outDir = mkdtempSync(join(cacheDir, "nucleos-docs-"));
  const astro = join(siteRoot, "node_modules", "astro", "bin", "astro.mjs");
  execFileSync(process.execPath, [astro, "build", "--outDir", outDir], {
    cwd: siteRoot,
    stdio: "pipe",
    maxBuffer: 256 * 1024 * 1024,
    env: { ...process.env, ASTRO_TELEMETRY_DISABLED: "1" },
  });
  return outDir;
}

export function walk(dir, ext) {
  const out = [];
  for (const name of readdirSync(dir)) {
    const p = join(dir, name);
    if (statSync(p).isDirectory()) out.push(...walk(p, ext));
    else if (!ext || p.endsWith(ext)) out.push(p);
  }
  return out;
}

/** Removes a directory made by `buildOnce`. */
export function cleanup(outDir) {
  if (!outDir) return; // the build threw before making one
  rmSync(outDir, { recursive: true, force: true });
}
