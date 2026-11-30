import assert from "node:assert/strict";
import { test } from "node:test";
import { entries, sidebarItems } from "../src/manifest.mjs";

for (const section of ["use", "develop"]) {
  test(`the ${section} sidebar group lists the section index then the manifest pages in order`, () => {
    const items = sidebarItems(section);
    const expected = [`${section}/index`, ...entries.filter((e) => e.section === section).map((e) => e.id)];
    assert.deepEqual(items.map((i) => i.slug), expected);
    assert.ok(items.length > 1);
  });
}
test("the section index entries are labelled so they do not repeat the group name", () => {
  for (const section of ["use", "develop"]) {
    const [first, ...rest] = sidebarItems(section);
    assert.equal(first.label, "Introduction");
    assert.ok(rest.every((i) => i.label === undefined));
  }
});
