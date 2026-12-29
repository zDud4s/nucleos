// @vitest-environment node
import { readFileSync, readdirSync } from "node:fs";
import { basename, join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

/**
 * The prohibitions of the living diagrams (the "diagramas vivos" design spec, §0.1/§0.2),
 * enforced by reading the source of every diagram folder (test files excluded):
 * no colour gradient on links, no fixed glow, no animation on static things.
 */
const moduleUrl = import.meta.url.startsWith("file:") ? import.meta.url : `file://${import.meta.url}`;
const dir = fileURLToPath(new URL("../", moduleUrl));

const sources = readdirSync(dir, { recursive: true, encoding: "utf8" })
  .map((name) => name.replace(/\\/g, "/"))
  // room/ is the owner-approved camadas v18 prototype ported as is (its own glow, motion and size), not a diagram of this scan.
  .filter((name) => /\.(ts|tsx|css)$/.test(name) && !/\.test\./.test(name) && !name.startsWith("room/"))
  .map((name) => ({ name, text: readFileSync(join(dir, name), "utf8") }));

// living/ is the owner-approved living logo prototype ported as is: it keeps its gradients, glow and
// transitions. Every other prohibition, and the size ceiling, still hold for it.
const notLiving = (name: string) => !name.startsWith("living/");

/** Source with comments removed, so prose that names a forbidden thing is not a violation. */
function code(text: string): string {
  return text.replace(/\/\*[\s\S]*?\*\//g, "").replace(/(^|[^:])\/\/.*$/gm, "$1");
}

function hits(re: RegExp, only?: (name: string) => boolean): string[] {
  const out: string[] = [];
  for (const { name, text } of sources) {
    if (only && !only(name)) continue;
    for (const [i, row] of code(text).split("\n").entries()) {
      if (re.test(row)) out.push(`${name}:${i + 1}: ${row.trim()}`);
    }
  }
  return out;
}

describe("prohibitions (source scan)", () => {
  it("scans the files it is meant to", () => {
    const names = sources.map((s) => s.name);
    for (const expected of ["encoding.ts", "encoding.tsx", "motion.css", "Comet.tsx", "Pause.tsx", "StaleBadge.tsx", "useOps.ts"]) {
      expect(names).toContain(`common/${expected}`);
    }
    expect(names).toContain("tree/model.ts");
    expect(names.some((n) => /\.test\./.test(n))).toBe(false);
  });

  it("has no colour gradient on links: the only gradient is the fade mask, all white", () => {
    const gradients = hits(/linear-?gradient|radial-?gradient|conic-?gradient/i, notLiving);
    expect(gradients.filter((g) => !g.startsWith("common/encoding.tsx:")), gradients.join("\n")).toEqual([]);
    const tsx = sources.find((s) => s.name === "common/encoding.tsx")!.text;
    const colours = [...code(tsx).matchAll(/stopColor=\{?["']?([^"'}\s/]+)/g)].map((m) => m[1]);
    expect(colours.length).toBeGreaterThan(0);
    for (const colour of colours) expect(colour).toBe("#fff");
    // the link stroke itself is a flat colour
    expect(code(tsx)).not.toMatch(/stroke=\{`?url\(/);
  });

  it("has no fixed glow", () => {
    const found = hits(/drop-shadow|box-shadow|boxShadow|text-shadow|textShadow|shadowBlur|filter\s*:\s*blur|feGaussianBlur|\bglow\b/i, notLiving);
    expect(found, found.join("\n")).toEqual([]);
  });

  it("has no arrows on links", () => {
    const found = hits(/markerEnd|marker-end|markerStart|marker-start|<marker\b/);
    expect(found, found.join("\n")).toEqual([]);
  });

  it("animates only in motion.css, and only the three motions", () => {
    const outside = hits(/@keyframes|\banimation(?:-[a-z-]+)?\s*:|\banimation[A-Z]\w*\s*[:=]|<animate|<animateTransform|\btransition\s*:\s*(?:all|none|opacity|transform|stroke|fill|[\d.]+m?s)\b|transition-property/, (n) => n !== "common/motion.css" && notLiving(n));
    expect(outside, outside.join("\n")).toEqual([]);
    // living/ may transition, and nothing more: it still animates nothing in CSS.
    const moving = hits(/@keyframes|\banimation(?:-[a-z-]+)?\s*:|\banimation[A-Z]\w*\s*[:=]|<animate|<animateTransform/, (n) => !notLiving(n));
    expect(moving, moving.join("\n")).toEqual([]);

    const css = code(sources.find((s) => s.name === "common/motion.css")!.text);
    const frames = [...css.matchAll(/@keyframes\s+([\w-]+)/g)].map((m) => m[1]).sort();
    expect(frames).toEqual(["dv-comet", "dv-spin", "dv-wave"]);
    for (const other of sources.filter((s) => s.name.endsWith(".css") && s.name !== "common/motion.css" && notLiving(s.name))) {
      expect(code(other.text), other.name).not.toMatch(/animation|@keyframes|transition/);
    }
  });

  it("only the motion classes are animated, and a global pause freezes them", () => {
    const css = code(sources.find((s) => s.name === "common/motion.css")!.text);
    const animated = [...css.matchAll(/([^{}]+)\{[^{}]*\banimation(?:-name)?\s*:[^{}]*\}/g)].flatMap((m) => m[1].split(",").map((s) => s.trim()));
    for (const selector of animated) {
      if (selector.includes("paused")) continue;
      expect(selector, selector).toMatch(/^\.dv-(comet|working-segment|wave)(:nth-of-type\(\d+\))?$/);
    }
    expect(css).toMatch(/\.dv-root\[data-paused="true"\][\s\S]*animation-play-state\s*:\s*paused/);
    expect(css).toMatch(/prefers-reduced-motion/);
  });

  it("dashes only through the future dash", () => {
    const found = hits(/strokeDasharray|stroke-dasharray/).filter((row) => !/FUTURE_DASH|\bdash\b/.test(row));
    expect(found, found.join("\n")).toEqual([]);
    const pattern = hits(/["'`]\d+(?:\.\d+)?[ ,]\d+(?:\.\d+)?["'`]/).filter((row) => /dash/i.test(row));
    expect(pattern.filter((row) => !row.startsWith("common/encoding.ts:")), pattern.join("\n")).toEqual([]);
  });

  it("never spends the UI's cyan: not the selection hex in a state, not the accent tokens", () => {
    const accent = hits(/--accent|\b(?:text|border|bg|stroke|fill|ring|outline)-accent\b/);
    expect(accent, accent.join("\n")).toEqual([]);
    const hex = hits(/#4fd1e0/i).filter((row) => !row.startsWith("common/encoding.ts:") || !/SELECTION_CYAN/.test(row));
    expect(hex, hex.join("\n")).toEqual([]);
  });

  it("keeps every file under the size ceiling", () => {
    for (const { name, text } of sources) expect(text.split("\n").length, basename(name)).toBeLessThanOrEqual(400);
  });
});
