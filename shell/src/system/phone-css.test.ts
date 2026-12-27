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

  it("is a single phone @media block", () => {
    expect(topLevelPreludes(section)).toEqual(["@media (max-width: 40rem), (max-height: 30rem) and (pointer: coarse)"]);
  });

  it("restyles the fixed-column rows", () => {
    for (const s of selectors) expect(section).toContain(s);
  });

  it("sets the 44px touch minimum and no wide fixed widths", () => {
    expect(section).toContain("min-height: var(--hit-min)");
    expect(section).not.toMatch(/(^|[;{\s])(min-)?width:\s*\d{3,}px/);
  });
});

describe("phone layout fixes", () => {
  const read = (path: string) =>
    readFileSync(join(PAGES, path), "utf8").replace(/\r\n/g, "\n").replace(/\/\*[\s\S]*?\*\//g, "");

  it("hangs the tower banner under the top bar only inside the page column", () => {
    expect(read("../remote/remote.css")).toMatch(
      /\.app-main \.tower-banner \{\s*top: calc\(var\(--topbar\) \+ env\(safe-area-inset-top, 0px\)\);/,
    );
  });

  it("lets the calendar toolbar shrink to the screen", () => {
    expect(read("calendar.css")).toMatch(/\.ui-page-actions:has\(> \.calendar-nav\) \{[^}]*min-width: 0;/);
  });

  it("wraps the waiting filter tabs", () => {
    expect(read("waiting/waiting-list.css")).toMatch(/\.wp-head-tools \.ui-switch \{[^}]*flex-wrap: wrap;/);
  });

  const PHONE = "@media (max-width: 40rem), (max-height: 30rem) and (pointer: coarse)";

  it("keeps the phone gutter over the stylesheet that loads after it", () => {
    expect(read("../app.css")).toMatch(/\n {2}main > \.app-page \{\s*padding-inline: max\(var\(--space-3\), env\(safe-area-inset-left/);
  });

  it("draws the project switcher inside its sheet", () => {
    expect(read("../app/phone/phone.css")).toMatch(/\.ui-sheet \.nav-switch-menu \{\s*position: static;\s*width: 100%;/);
  });

  it("gives the top bar's title the room the wordmark took", () => {
    const css = read("../app/phone/phone.css");
    expect(css).toMatch(/\.topbar \.nav-switch \{\s*flex: 0 1 auto;/);
    expect(css).toMatch(/\.topbar \.nav-switch-text:has\(> \.nav-switch-wordmark\) \{\s*display: none;/);
  });

  it("opens the chats list over the whole width", () => {
    expect(read("chats.css")).toMatch(/\.chats-layout > \.chats-rail \{[^}]*inset-inline: 0;\s*width: auto;/);
  });

  it("stacks the waiting detail under the list", () => {
    const css = read("waiting/waiting-list.css");
    const phone = css.slice(css.indexOf(PHONE));
    expect(phone).toMatch(/\.wp-root \{ height: auto; \}/);
    expect(phone).toMatch(/\.wp-inbox \{[^}]*flex-direction: column;/);
  });

  it("keeps Send and Stop on screen by wrapping the composer row", () => {
    const css = read("chats.css");
    expect(css).toMatch(/\.chats-composer-actions \{\s*flex-wrap: wrap;\s*\}\s*\.chats-composer-actions > \.chats-composer-gap/);
    expect(css).toMatch(/\.chats-composer-actions > \.chats-send \{\s*margin-inline-start: auto;/);
  });

  it("gives Chats and Voice what the top bar leaves", () => {
    const css = read("../app.css");
    expect(css).toContain(PHONE);
    expect(css).toMatch(/> \.voice-room\) > \.app-page \{\s*flex: 1 1 0;[^}]*height: auto;/);
  });

  it("insets the bars from a sideways notch", () => {
    const css = read("../app/phone/phone.css");
    expect(css).toContain("max(0.5rem, env(safe-area-inset-left))");
    expect(css).toContain("env(safe-area-inset-bottom) env(safe-area-inset-left)");
  });

  it("contains the matrix, the advice table and the analytics sections", () => {
    expect(read("teams.css")).toMatch(/\.teams-matrix-cell \{\s*position: relative;/);
    expect(read("system.css")).toMatch(/\.sy-table-scroll \{\s*overflow-x: auto;/);
    expect(read("../analytics/analytics.css")).toMatch(/\.an-head > \.ui-switch \{[^}]*overflow-x: auto;/);
    expect(read("contacts.css")).toMatch(/:has\(> \.contacts-conflict\) \{\s*padding-inline-end/);
  });

  it("makes buttons finger-sized on touch only", () => {
    expect(read("../app.css")).toMatch(/@media \(pointer: coarse\) \{\s*\.ui-button \{\s*min-height: var\(--hit-min\);/);
    expect(read("../app/phone/phone.css")).toMatch(/\.more-stop button \{\s*min-height: 2\.75rem;/);
    expect(read("feed.css")).toMatch(/@media \(pointer: coarse\) \{\s*\.feed-verdict-count \{\s*min-height/);
    expect(read("../remote/remote.css")).toMatch(/\.remote-pairing-form input \{[^}]*min-height: var\(--hit-min\)/);
  });
});
