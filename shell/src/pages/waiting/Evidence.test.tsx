import { describe, expect, it } from "vitest";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { render } from "@testing-library/react";
import type { WaitingEvidence } from "../../data/waiting-items";
import { Evidence } from "./Evidence";

describe("Evidence", () => {
  it("renders every known kind and skips an unknown one", () => {
    const ev: WaitingEvidence[] = [
      { kind: "list", rows: [{ mark: "add", text: "x" }] },
      { kind: "files", rows: [{ text: "f", add: "+1", del: "−1" }] },
      { kind: "commits", rows: [{ text: "c", add: "+1", del: "−1", note: "abc" }] },
      { kind: "tradeoffs", cols: [{ name: "A", points: [{ sign: "+", text: "p" }] }] },
      { kind: "compare", names: ["A", "B"], tags: ["a", "b"], rows: [{ k: "k", a: "1", b: "1" }] },
      { kind: "facts", rows: [{ k: "k", v: "v" }] },
      { kind: "future", anything: true },
    ];
    const { container } = render(<Evidence evidence={ev} />);
    expect(container.querySelectorAll(".wp-ev").length).toBe(6);
    expect(container.textContent).toContain("Same on both");
    expect(container.textContent).toContain("Added: ");
  });

  it("marks identifiers in backticks as code", () => {
    const { container } = render(<Evidence evidence={[{ kind: "facts", rows: [{ k: "k", v: "run `cargo test` now" }] }]} />);
    expect(container.querySelector("code.wp-code")?.textContent).toBe("cargo test");
  });
});

const moduleUrl = import.meta.url.startsWith("file:") ? import.meta.url : `file://${import.meta.url}`;

describe("waiting-detail.css", () => {
  const css = readFileSync(fileURLToPath(new URL("./waiting-detail.css", moduleUrl)), "utf8");
  const rules = css.match(/[^{}]+\{[^}]*\}/g) ?? [];

  it("uses the pending (amber) tone on the impact pill only", () => {
    for (const r of rules.filter((x) => x.includes("--tone-pending"))) expect(r).toContain(".wp-impact");
  });

  it("has no side stripes and only transitions on background-color, transform and opacity", () => {
    expect(css).not.toMatch(/border-(left|right)\s*:\s*[2-9]px/);
    for (const m of css.matchAll(/transition\s*:\s*([^;}]+)/g)) {
      expect(m[1]).toMatch(/^\s*(background-color|transform|opacity)\b/);
    }
    expect(css).toContain("prefers-reduced-motion");
  });
});
