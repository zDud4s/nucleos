// @vitest-environment node
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

/**
 * The armed ring, read out of the sheet.
 *
 * jsdom applies no stylesheet, so a component test can say a button is armed and cannot say
 * anybody could tell. This is where that claim lives. Comments are stripped first, so a scanner
 * does not fail on prose in the sheet that names the colours it forbids.
 */
const ui = readFileSync(join(dirname(fileURLToPath(import.meta.url)), "..", "ui.css"), "utf8").replace(
  /\/\*[\s\S]*?\*\//g,
  "",
);

describe("the armed ring", () => {
  it("the armed ring is one colour, and it is one you can see", () => {
    const outer = /\.ui-confirm-armed\s*>\s*\.ui-button\s*\{([^}]*)\}/.exec(ui);
    expect(outer).not.toBeNull();
    expect(outer?.[1]).toMatch(/box-shadow:\s*0\s+0\s+0\s+3px\s+var\(--text\)/);

    // Three rules name the armed state, and exactly two of them DRAW: the outer ring and
    // the inset one for the track that clips it. The third moves the focus ring off it and
    // paints nothing. A third ring would be a variant
    // answering "is this live?" in its own colour again, at poor contrast.
    //
    // A rule that names the class only to EXCLUDE it — `:not(.ui-confirm-armed)`, the at-rest
    // outline of an offer inside a mode switch — styles the unarmed state and is not counted.
    const armed = ui
      .split("}")
      .filter((chunk) => chunk.replace(/:not\(\.ui-confirm-armed\)/g, "").includes("ui-confirm-armed"));
    expect(armed).toHaveLength(3);

    const rings = armed.filter((chunk) => chunk.includes("box-shadow"));
    expect(rings).toHaveLength(2);
    for (const chunk of rings) {
      expect(chunk).toMatch(/box-shadow:[^;]*var\(--text\)/);
    }
    for (const chunk of armed) {
      expect(chunk).not.toMatch(/var\(--border-strong\)|var\(--tone-danger/);
    }
  });

  it("a quiet interlock has a box for its ring to sit on", () => {
    // The quiet button carries its own box at rest, so arming adds a ring and moves nothing.
    const quiet = /(?:^|\})\s*\.ui-button-quiet\s*\{([^}]*)\}/.exec(ui);
    expect(quiet?.[1]).toMatch(/min-height:\s*1\.75rem/);
    expect(quiet?.[1]).toMatch(/padding:\s*0\s+var\(--space-2\)/);
    expect(ui).not.toMatch(/\.ui-confirm-armed\s*>\s*\.ui-button-quiet/);
  });

  it("the focus ring and the armed ring do not share a band", () => {
    const focus = /\.ui-confirm-armed\s*>\s*\.ui-button:focus-visible\s*\{([^}]*)\}/.exec(ui);
    expect(focus).not.toBeNull();

    // The armed shadow occupies 0-3px out and `base.css` draws focus at `outline-offset: 2px`,
    // so 2px of the cyan composited over the ring and measured 1.3:1 against it. At 4px the
    // outline is 4-6px out, on the surface, where it measures 3.9:1.
    expect(focus?.[1]).toMatch(/outline-offset:\s*4px/);
  });

  it("the two labels stack in one cell, so the button is the wider of them", () => {
    const stack = /(?:^|\})\s*\.ui-confirm-stack\s*\{([^}]*)\}/.exec(ui);
    expect(stack).not.toBeNull();
    expect(stack?.[1]).toMatch(/display:\s*inline-grid/);

    // Both children in the same area is the whole mechanism: the cell is the wider of the two
    // labels, and the one not showing still occupies it. jsdom applies no stylesheet, so the
    // component test can say a label is `aria-hidden` and only this can say it is invisible.
    const child = /\.ui-confirm-stack\s*>\s*\*\s*\{([^}]*)\}/.exec(ui);
    expect(child?.[1]).toMatch(/grid-area:\s*label/);

    const hidden = /\.ui-confirm-stack\s*>\s*\[aria-hidden="true"\]\s*\{([^}]*)\}/.exec(ui);
    expect(hidden?.[1]).toMatch(/visibility:\s*hidden/);
  });
});
