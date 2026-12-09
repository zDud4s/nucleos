import assert from "node:assert/strict";
import { test } from "node:test";
import { rewriteHtml, styleSheet } from "../integrations/externalize-inline.mjs";

const run = (html) => {
  const ctx = { base: "/docs", scripts: new Map(), rules: new Map(), reveal: false };
  return { out: rewriteHtml(html, ctx), ctx };
};

test("double, single and unquoted style attributes are all rewritten", () => {
  const { out, ctx } = run(
    `<head></head><i style="--a: 1"></i><i style='--b: 2'></i><i style=--c:3 class=x></i>`,
  );
  assert.doesNotMatch(out, /\sstyle=/);
  assert.deepEqual([...ctx.rules.values()].sort(), ["--a: 1", "--b: 2", "--c:3"]);
  assert.match(out, /class=x/);
});

test("generated rules use a doubled selector so they beat class rules", () => {
  const css = styleSheet(new Map([["abc", "padding: 0"]]), false);
  assert.match(css, /\[data-s="abc"\]\[data-s="abc"\]\{padding: 0\}/);
});

test("display:none becomes a script-revealed hidden state, not an always-visible element", () => {
  const { out, ctx } = run(`<head></head><kbd class="a" style="display: none">k</kbd>`);
  assert.match(out, /<kbd class="a" data-js-show="">/);
  assert.equal(ctx.reveal, true);
  assert.match(out, /<script src="\/docs\/_inline\/reveal\.js" defer><\/script><\/head>/);
  assert.match(styleSheet(new Map(), true), /\[data-js-show\]\[data-js-show\]\{display:none\}/);
});

test("script attributes survive and the base comes from the context", () => {
  const { out, ctx } = run(
    `<script type="module" async data-x='1'>console.log(1)</script><script type=application/json>{}</script>`,
  );
  assert.match(out, /<script type="module" async data-x='1' src="\/docs\/_inline\/[0-9a-f]{12}\.js"><\/script>/);
  assert.match(out, /<script type=application\/json>\{\}<\/script>/);
  assert.equal(ctx.scripts.size, 1);
});

test("markup inside script bodies is not touched", () => {
  const { out } = run(`<script>el.innerHTML = '<i style="x:1"></i>'</script>`);
  assert.doesNotMatch(out, /data-s/);
});
