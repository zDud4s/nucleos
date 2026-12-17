import { readdirSync, readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

/**
 * One arithmetic owns the phrase "waiting on you": the Waiting page's own six
 * decision lists, shown on Home and on the rail badge. Every other surface
 * names the noun it actually counts — proposals, team actions, runs awaiting
 * approval, notes proposed. Eight pages once said "waiting on you" about
 * eight different numbers, and a reader had no way to tell which one was the
 * queue. This test is the fence: a new page that borrows the phrase fails here
 * rather than in a screenshot nobody reads.
 *
 * The Waiting inbox (the module directory waiting/) says the phrase nowhere, so Home
 * is the only page that owns it. Other page sub-directories (files/, ...) are scanned
 * too, so a split page cannot hide the phrase from the fence.
 */

const moduleUrl = import.meta.url.startsWith("file:")
  ? import.meta.url
  : `file://${import.meta.url}`;
const repoRoot = fileURLToPath(new URL("../../../", moduleUrl));
const pagesDir = `${repoRoot}shell/src/pages`;

const PHRASE = /waiting on you/i;

function pageSources(): Map<string, string> {
  const names = (readdirSync(pagesDir, { recursive: true }) as string[])
    .map((name) => name.split("\\").join("/"))
    .filter((name) => name.endsWith(".tsx") && !name.endsWith(".test.tsx"));
  expect(names.length, `no pages found under ${pagesDir}`).toBeGreaterThan(0);
  return new Map(
    names.map((name) => [name, readFileSync(`${pagesDir}/${name}`, "utf8")]),
  );
}

describe("the bare phrase 'waiting on you'", () => {
  it("one page owns the bare phrase", () => {
    const sources = pageSources();
    const matching = [...sources]
      .filter(([, source]) =>
        source.split(/\r?\n/).some((line) => PHRASE.test(line)),
      )
      .map(([name]) => name)
      .sort();

    expect(matching).toEqual(["Home.tsx"]);

    const home = sources.get("Home.tsx")!;
    expect(
      home.split(/\r?\n/).filter((line) => PHRASE.test(line)).length,
    ).toBeGreaterThan(0);
  });

  it("the rail badge is fed by the one count", () => {
    const appShell = readFileSync(
      `${repoRoot}shell/src/app/AppShell.tsx`,
      "utf8",
    );
    expect(appShell).toContain("useWaitingCount(");
    expect(appShell).not.toContain("proposals.data?.length");
  });
});
