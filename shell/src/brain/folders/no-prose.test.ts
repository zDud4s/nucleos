// @vitest-environment node
import { readdirSync, readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const here = dirname(fileURLToPath(import.meta.url));

/** The new folder files: this directory's components and the data hooks. */
function newShellFiles(): { name: string; source: string }[] {
  const own = readdirSync(here)
    .filter((f) => /\.tsx?$/.test(f) && !/\.test\.tsx?$/.test(f))
    .map((f) => join(here, f));
  return [...own, join(here, "..", "..", "data", "brain-folders.ts")].map((file) => ({
    name: file,
    source: readFileSync(file, "utf8"),
  }));
}

describe("the folder files carry no explanatory paragraphs", () => {
  it("finds the files it is meant to guard", () => {
    const names = newShellFiles().map((f) => f.name);
    expect(names.some((n) => n.endsWith("FolderTree.tsx"))).toBe(true);
    expect(names.some((n) => n.endsWith("brain-folders.ts"))).toBe(true);
  });

  it("draws no <p> element; explanation lives in a Tip, a Term, a Disclosure or a title", () => {
    for (const { name, source } of newShellFiles()) {
      expect(source, name).not.toMatch(/<p[\s>]/);
    }
  });
});
