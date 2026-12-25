// @vitest-environment node
//
// Spec R7.6 / R7.7 (phone half): the Autopilot and System phone rules live only inside one
// `max-width: 40rem` block, so desktop is untouched, and they carry the 44px touch minimum.
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const PAGES = join(dirname(fileURLToPath(import.meta.url)), "..", "pages");
const PHONE_HEADER = "/* ================================================================ phone == */";

/** The text after the phone banner, comments stripped. */
function phoneSection(file: string): string {
  const css = readFileSync(join(PAGES, file), "utf8");
  const at = css.indexOf(PHONE_HEADER);
  expect(at, `${file} has a phone section`).toBeGreaterThan(-1);
  return css.slice(at + PHONE_HEADER.length).replace(/\/\*[\s\S]*?\*\//g, "");
}

/** The prelude of every top-level block of `css`. */
function topLevelPreludes(css: string): string[] {
  const out: string[] = [];
  let depth = 0;
  let buf = "";
  for (const ch of css) {
    if (ch === "{") {
      if (depth === 0) out.push(buf.trim());
      depth += 1;
      buf = "";
    } else if (ch === "}") {
      depth -= 1;
      buf = "";
    } else {
      buf += ch;
    }
  }
  expect(depth).toBe(0);
  return out;
}

describe.each([
  ["autopilot.css", [".ap-trigger-row", ".ap-feed-line", ".ap-job", ".ap-fan-stage"]],
  ["system.css", [".sy-backup-row", ".sy-token-row", ".sy-sidecar-row", ".sy-list-scroll"]],
])("%s phone section", (file, selectors) => {
  const section = phoneSection(file);

  it("is a single @media (max-width: 40rem) block", () => {
    expect(topLevelPreludes(section)).toEqual(["@media (max-width: 40rem)"]);
  });

  it("restyles the fixed-column rows", () => {
    for (const s of selectors) expect(section).toContain(s);
  });

  it("sets the 44px touch minimum and no wide fixed widths", () => {
    expect(section).toContain("min-height: var(--hit-min)");
    expect(section).not.toMatch(/(^|[;{\s])(min-)?width:\s*\d{3,}px/);
  });
});
