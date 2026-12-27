import { createHash } from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { defineConfig, mergeConfig } from "vite";

import appConfig from "./vite.config.ts";

const adapter = (file) => fileURLToPath(new URL(`./src/remote/adapters/${file}.ts`, import.meta.url));

/**
 * The browser build served by the remote gateway: the app's own config with the entry swapped,
 * somewhere else to land, and every Tauri module replaced by a browser adapter.
 *
 * It merges over `vite.config.ts` rather than restating it, for the reason `preview.vite.config.mjs`
 * gives: what is served must be what ships.
 *
 * `dist-remote/` and never `dist/`: `tauri::generate_context!()` embeds `dist/` at compile time, so
 * a build that wrote there would put the browser build inside the next desktop binary.
 *
 * The gateway serves `index.html` (it substitutes the CSP nonce in that file only), but Vite names
 * the output after the input, `remote.html`; the small plugin below renames it once written.
 */
function indexAsIndex(outDir) {
  return {
    name: "remote-index-name",
    apply: "build",
    closeBundle() {
      const from = path.resolve(outDir, "remote.html");
      if (fs.existsSync(from)) fs.renameSync(from, path.resolve(outDir, "index.html"));
    },
  };
}

/**
 * Stamps the service worker and publishes the build id (spec R1, plugin Vite).
 *
 * - `BUILD_ID`: short sha256 of the sorted hashed file names plus `offline.html`, `offline.css` and
 *   the icons.
 * - `__PRECACHE__`: a closed list, the offline page, `/icons/*`, and the files of the ENTRY chunk
 *   (its static imports, their CSS and fonts). Lazy chunks, `models/`, `docs/` and the SVGs are not
 *   in it; lazy chunks are cached at run time by the worker (cache-first, immutable).
 * - `version.json`: `{"build":"<id>"}`, so the page can compare itself with the worker.
 *
 * Runs in `closeBundle`, after Vite has emptied and filled `outDir`; `stage-docs.mjs` runs later
 * and touches none of these files.
 */
function serviceWorkerStamp(outDir) {
  let entryFiles = [];
  let hashedNames = [];
  return {
    name: "remote-sw-stamp",
    apply: "build",
    generateBundle(_options, bundle) {
      hashedNames = Object.keys(bundle).sort();
      const seen = new Set();
      const entryFile = new Set();
      const visit = (fileName) => {
        const chunk = bundle[fileName];
        if (!chunk || chunk.type !== "chunk" || seen.has(fileName)) return;
        seen.add(fileName);
        entryFile.add(fileName);
        for (const css of chunk.viteMetadata?.importedCss ?? []) entryFile.add(css);
        for (const asset of chunk.viteMetadata?.importedAssets ?? []) entryFile.add(asset);
        for (const imported of chunk.imports) visit(imported); // static imports only
      };
      for (const [fileName, chunk] of Object.entries(bundle)) {
        if (chunk.type === "chunk" && chunk.isEntry) visit(fileName);
      }
      entryFiles = [...entryFile].filter((f) => /\.(js|css|woff2)$/.test(f)).sort();
    },
    closeBundle() {
      const swPath = path.resolve(outDir, "sw.js");
      if (!fs.existsSync(swPath)) return;
      const publicDir = fileURLToPath(new URL("./public", import.meta.url));
      const offline = fs.readFileSync(path.resolve(publicDir, "offline.html"));
      const icons = fs
        .readdirSync(path.resolve(publicDir, "icons"))
        .filter((f) => f.endsWith(".png"))
        .sort()
        .map((f) => `/icons/${f}`);
      const hash = createHash("sha256").update(hashedNames.join("\n")).update(offline);
      // These keep their names across builds, so only their bytes can change the id.
      for (const file of ["/offline.css", ...icons]) hash.update(fs.readFileSync(path.join(publicDir, file)));
      const build = hash.digest("hex").slice(0, 10);
      const precache = ["/offline.html", "/offline.css", ...icons, ...entryFiles.map((f) => `/${f}`)];
      const source = fs.readFileSync(swPath, "utf8");
      fs.writeFileSync(
        swPath,
        source.replace("__BUILD_ID__", build).replace("__PRECACHE__", JSON.stringify(precache)),
      );
      fs.writeFileSync(path.resolve(outDir, "version.json"), JSON.stringify({ build }));
    },
  };
}

export default defineConfig(async (env) => {
  const base = typeof appConfig === "function" ? await appConfig(env) : appConfig;
  const outDir = fileURLToPath(new URL("./dist-remote", import.meta.url));

  return mergeConfig(base, {
    plugins: [indexAsIndex(outDir), serviceWorkerStamp(outDir)],
    resolve: {
      alias: {
        "@tauri-apps/api/core": adapter("core"),
        "@tauri-apps/api/event": adapter("event"),
        "@tauri-apps/api/window": adapter("window"),
        "@tauri-apps/api/path": adapter("path"),
        "@tauri-apps/plugin-opener": adapter("opener"),
        "@tauri-apps/plugin-notification": adapter("notification"),
        "@tauri-apps/plugin-dialog": adapter("dialog"),
        "@tauri-apps/plugin-process": adapter("process"),
        "@tauri-apps/plugin-updater": adapter("updater"),
      },
    },
    build: {
      outDir: "dist-remote",
      emptyOutDir: true,
      rollupOptions: {
        input: fileURLToPath(new URL("./remote.html", import.meta.url)),
      },
    },
  });
});
