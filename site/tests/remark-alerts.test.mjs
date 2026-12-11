import assert from "node:assert/strict";
import { test } from "node:test";
import remarkAlerts from "../src/remark-alerts.mjs";

const text = (value) => ({ type: "text", value });
const para = (...children) => ({ type: "paragraph", children });
const run = (children) => {
  const tree = { type: "root", children };
  remarkAlerts()(tree);
  return tree;
};

const CASES = [
  ["NOTE", "note", "Note"],
  ["IMPORTANT", "note", "Important"],
  ["TIP", "tip", "Tip"],
  ["WARNING", "caution", "Warning"],
  ["CAUTION", "danger", "Caution"],
];

for (const [kind, variant, title] of CASES) {
  test(`[!${kind}] becomes a ${variant} aside titled ${title}`, () => {
    const tree = run([
      { type: "blockquote", children: [para(text(`[!${kind}]\nBody text`))] },
    ]);
    const aside = tree.children[0];
    assert.equal(aside.data.hName, "aside");
    assert.equal(aside.data.hProperties["aria-label"], title);
    assert.match(String(aside.data.hProperties.className), new RegExp(`starlight-aside--${variant}`));
    const [head, content] = aside.children;
    assert.equal(head.data.hName, "p");
    assert.match(String(head.data.hProperties.className), /starlight-aside__title/);
    assert.equal(content.data.hName, "div");
    assert.match(String(content.data.hProperties.className), /starlight-aside__content/);
    const json = JSON.stringify(content);
    assert.ok(json.includes("Body text"));
    assert.ok(!json.includes("[!"));
  });
}

test("a marker-only first paragraph is dropped and later paragraphs stay", () => {
  const tree = run([
    { type: "blockquote", children: [para(text("[!TIP]")), para(text("Second"))] },
  ]);
  const content = tree.children[0].children[1];
  assert.equal(content.children.length, 1);
  assert.ok(JSON.stringify(content).includes("Second"));
});

test("a plain blockquote is left alone", () => {
  const tree = run([{ type: "blockquote", children: [para(text("just a quote"))] }]);
  assert.equal(tree.children[0].type, "blockquote");
});
