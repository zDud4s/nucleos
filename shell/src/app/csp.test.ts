// @vitest-environment node
import { readFileSync } from "node:fs";
import { resolve } from "node:path";

import { describe, expect, it } from "vitest";

/**
 * The two Content-Security-Policies, read as the configuration rather than as a running page.
 *
 * `scripts/csp-gate.mjs` is the real measurement, run under the shipped `csp`, so `devCsp` (what
 * `tauri dev` serves) has no measurement anywhere. This file is the cheap always-on half: it reads
 * both policies and asserts the properties that were once found missing.
 */
/* From the runner's root — `shell/` — and not from `import.meta.url`, which in a transformed module
   is not a `file:` URL and cannot be turned into a path. */
const CONFIG = JSON.parse(
  readFileSync(resolve(process.cwd(), "src-tauri/tauri.conf.json"), "utf8"),
) as { app: { security: { csp: Record<string, string>; devCsp: Record<string, string> } } };

const POLICIES: [string, Record<string, string>][] = [
  ["csp", CONFIG.app.security.csp],
  ["devCsp", CONFIG.app.security.devCsp],
];

describe.each(POLICIES)("the %s policy", (_name, policy) => {
  /**
   * Silero VAD runs in onnxruntime-web (WebAssembly), and Chromium (WebView2) refuses to compile
   * any WebAssembly unless `script-src` grants it (`CompileError ... 'unsafe-eval' is not an
   * allowed source`). Adding `'wasm-unsafe-eval'` alone fixed it.
   *
   * Without it `loadSileroSession` silently falls back to an energy threshold, which a fan or a
   * fridge clears; the only sign is one line of status text.
   *
   * `'wasm-unsafe-eval'` and NOT `'unsafe-eval'`: the narrow one permits WebAssembly compilation and
   * nothing else, where the broad one would hand `eval` back to every script on the page.
   */
  it("lets the app compile WebAssembly, which is what Silero VAD is", () => {
    const scriptSrc = policy["script-src"].split(/\s+/);

    expect(scriptSrc).toContain("'wasm-unsafe-eval'");
    expect(scriptSrc).not.toContain("'unsafe-eval'");
  });

  /**
   * The conversation mode plays every spoken answer from a `blob:` URL (`data/conversation.ts`,
   * `play`). With no `media-src` the directive falls back to `default-src 'self'`, which refuses
   * `blob:`: the `<audio>` element errors after the turn was heard and answered.
   */
  it("lets an answer play from a blob: URL", () => {
    const mediaSrc = (policy["media-src"] ?? "").split(/\s+/);

    expect(mediaSrc).toContain("blob:");
  });
});
