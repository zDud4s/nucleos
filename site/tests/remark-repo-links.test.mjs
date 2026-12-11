import assert from "node:assert/strict";
import path from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import remarkRepoLinks from "../src/remark-repo-links.mjs";
import { DOCS_BASE, REPO_URL } from "../src/manifest.mjs";

const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");

const text = (value) => ({ type: "text", value });
const run = (source, children) => {
  const tree = { type: "root", children };
  const file = { path: path.join(repoRoot, source), data: { astro: { frontmatter: {} } } };
  remarkRepoLinks()(tree, file);
  return { tree, file };
};
const link = (url, kids = [text("x")]) => ({ type: "link", url, children: kids });

test("a link to a manifest source becomes a /docs/ page link", () => {
  const { tree } = run("README.md", [{ type: "paragraph", children: [link("REMOTE_ACCESS.md#a")] }]);
  assert.equal(tree.children[0].children[0].url, "/docs/use/remote-access/#a");
});

test("a link to a file outside the manifest becomes a repo blob URL", () => {
  const { tree } = run("README.md", [{ type: "paragraph", children: [link("rust-toolchain.toml")] }]);
  assert.equal(tree.children[0].children[0].url, `${REPO_URL}/blob/master/rust-toolchain.toml`);
});

test("a link to a directory becomes a repo tree URL, resolved against the source folder", () => {
  const { tree } = run("shell/README.md", [{ type: "paragraph", children: [link("../core/hooks/")] }]);
  assert.equal(tree.children[0].children[0].url, `${REPO_URL}/tree/master/core/hooks`);
  const again = run("README.md", [{ type: "paragraph", children: [link("core")] }]);
  assert.equal(again.tree.children[0].children[0].url, `${REPO_URL}/tree/master/core`);
});

test("definitions are rewritten like inline links", () => {
  const { tree } = run("README.md", [{ type: "definition", identifier: "l", url: "LICENSE" }]);
  assert.equal(tree.children[0].url, `${REPO_URL}/blob/master/LICENSE`);
});

test("external and anchor links are untouched", () => {
  const { tree } = run("README.md", [
    { type: "paragraph", children: [link("https://example.com/a"), link("#top"), link("mailto:a@b.c")] },
  ]);
  assert.deepEqual(
    tree.children[0].children.map((n) => n.url),
    ["https://example.com/a", "#top", "mailto:a@b.c"],
  );
});

test("images are stripped, and a link that only wrapped an image goes with it", () => {
  const img = { type: "image", url: "https://img.shields.io/badge/x.svg", alt: "badge" };
  const rel = { type: "image", url: "docs/a.png", alt: "a" };
  const { tree } = run("README.md", [
    { type: "paragraph", children: [link("LICENSE", [img]), text("keep"), rel] },
    { type: "paragraph", children: [img] },
  ]);
  assert.equal(tree.children.length, 1);
  assert.deepEqual(tree.children[0].children.map((n) => n.type), ["text"]);
});

test("an image the site serves under /docs/ is kept", () => {
  const img = { type: "image", url: `${DOCS_BASE}/architecture.svg`, alt: "diagram" };
  const { tree } = run("docs/develop/architecture.md", [{ type: "paragraph", children: [img] }]);
  assert.equal(tree.children[0].children[0].url, `${DOCS_BASE}/architecture.svg`);
});

test("raw <img> html is stripped and raw <a href> is rewritten", () => {
  const { tree } = run("README.md", [
    { type: "html", value: `<p><img src="a.png" alt=x> hi <a href='LICENSE'>l</a></p>` },
  ]);
  assert.equal(tree.children[0].value, `<p> hi <a href='${REPO_URL}/blob/master/LICENSE'>l</a></p>`);
});

test("slugs are set for manifest, use and develop sources", () => {
  assert.equal(run("README.md", []).file.data.astro.frontmatter.slug, "use/overview");
  assert.equal(run("docs/index.md", []).file.data.astro.frontmatter.slug, "/");
  assert.equal(run("THREAT_MODEL.md", []).file.data.astro.frontmatter.slug, "develop/threat-model");
  assert.equal(run("docs/use/install.md", []).file.data.astro.frontmatter.slug, "use/install");
  assert.equal(run("docs/develop/index.md", []).file.data.astro.frontmatter.slug, "develop");
});

test("docs/use/index.md reaches the threat-model page through ../../THREAT_MODEL.md", () => {
  const { tree } = run("docs/use/index.md", [
    { type: "paragraph", children: [link("../../THREAT_MODEL.md")] },
  ]);
  assert.equal(tree.children[0].children[0].url, "/docs/develop/threat-model/");
});

test("a link to a docs/use or docs/develop page stays on the site", () => {
  const { tree } = run("README.md", [
    {
      type: "paragraph",
      children: [link("docs/use/index.md"), link("docs/develop/guide.md#x"), link("docs/plans/a.md")],
    },
  ]);
  assert.deepEqual(
    tree.children[0].children.map((n) => n.url),
    ["/docs/use/", "/docs/develop/guide/#x", `${REPO_URL}/blob/master/docs/plans/a.md`],
  );
});
