// @vitest-environment node
//
// Phone rules of the tier 3 / 4 pages (spec R7.15-R7.19): each page has its phone change inside a
// phone media block, and the desktop rules stay outside it. The CSS is read as text.
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const SRC = join(dirname(fileURLToPath(import.meta.url)), "..");

/** The body of every `@media (max-width: 40rem) { ... }` block of a stylesheet, braces balanced. */
function phoneBlocks(rel: string): string[] {
  const css = readFileSync(join(SRC, rel), "utf8");
  const out: string[] = [];
  const re = /@media\s*\(max-width:\s*40rem\)(?:,\s*\(max-height:\s*30rem\)\s*and\s*\(pointer:\s*coarse\))?\s*\{/g;
  let m: RegExpExecArray | null;
  while ((m = re.exec(css)) !== null) {
    let depth = 1;
    let i = m.index + m[0].length;
    const start = i;
    while (i < css.length && depth > 0) {
      if (css[i] === "{") depth += 1;
      else if (css[i] === "}") depth -= 1;
      i += 1;
    }
    out.push(css.slice(start, i - 1));
  }
  return out;
}

const phone = (rel: string) => phoneBlocks(rel).join("\n");

describe("tier 3 and 4 phone CSS", () => {
  it("Analytics: charts pan vertically and ranked rows shrink", () => {
    const css = phone("analytics/analytics.css");
    expect(css).toContain("touch-action: pan-y");
    expect(css).toMatch(/\.an-top-link\s*\{[^}]*minmax\(0, 1fr\)/);
  });

  it("Council: the row takes two lines and the SVG room is hidden", () => {
    const css = phone("pages/council.css");
    expect(css).toMatch(/\.council-row-link\s*\{[^}]*grid-template-columns:\s*minmax\(0, 1fr\) auto/);
    expect(css).toMatch(/\.council-court-stage\s*\{[^}]*display:\s*none/);
  });

  it("Voice: capture buttons are 56px, the dock clears the safe area and shortcuts are hidden", () => {
    const css = phone("pages/voice.css");
    expect(css).toMatch(/\.voice-capture-buttons \.ui-button\s*\{[^}]*min-height:\s*3\.5rem/);
    expect(css).toContain("env(safe-area-inset-bottom)");
    expect(css).toMatch(/\.voice-kbd\s*\{[^}]*display:\s*none/);
  });

  it("Files: one-column header, the table scrolls inside its wrap", () => {
    const css = phone("pages/files.css");
    expect(css).toMatch(/\.fi-table-wrap\s*\{[^}]*overflow-x:\s*auto/);
    expect(css).toMatch(/grid-template-columns:\s*minmax\(0, 1fr\)/);
  });

  it("Web: nothing in the page pushes it wider than the screen", () => {
    const css = phone("pages/web.css");
    expect(css).toMatch(/\.web-detail pre\s*\{[^}]*overflow-x:\s*auto/);
    expect(css).toContain("overflow-wrap: anywhere");
  });

  it("the desktop rules stay outside the phone blocks", () => {
    const files = readFileSync(join(SRC, "pages/files.css"), "utf8");
    const outside = files.replace(phoneBlocks("pages/files.css").join(""), "");
    expect(outside).toContain("grid-template-columns: minmax(max-content, 1fr) minmax(12rem, 22rem) minmax(max-content, 1fr)");
  });
});
