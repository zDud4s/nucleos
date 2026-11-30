import path from "node:path";
import { entries } from "./manifest.mjs";

const bySource = new Map(entries.map((e) => [e.source, e]));

function plainText(node) {
  if (node.value) return node.value;
  return (node.children ?? []).map(plainText).join("");
}

function visit(node, fn) {
  fn(node);
  for (const child of node.children ?? []) visit(child, fn);
}

// Repo-relative path of the markdown file being processed (the site lives in <repo>/site).
function repoRelative(file) {
  const repoRoot = path.resolve(process.cwd(), "..");
  return path.relative(repoRoot, file.path).split(path.sep).join("/");
}

export default function remarkRepoLinks() {
  return (tree, file) => {
    const self = bySource.get(repoRelative(file));

    if (self) {
      // starlight-links-validator derives a page's identity from its path under
      // src/content/docs; files read in place from the repo root need the slug stated.
      const frontmatter = file.data?.astro?.frontmatter;
      if (frontmatter) frontmatter.slug = self.id === "index" ? "/" : self.id;

      const idx = (tree.children ?? []).findIndex((n) => n.type === "heading" && n.depth === 1);
      if (idx !== -1 && plainText(tree.children[idx]).trim() === self.title) {
        tree.children.splice(idx, 1);
      }
    }

    visit(tree, (node) => {
      if (node.type !== "link" || typeof node.url !== "string") return;
      if (/^([a-z][a-z0-9+.-]*:|#|\/\/)/i.test(node.url)) return;
      const [target, hash] = node.url.split("#");
      if (!target) return;
      const resolved = path
        .posix.normalize(path.posix.join(path.posix.dirname(repoRelative(file)), target));
      const hit = bySource.get(resolved);
      if (!hit) return;
      const slash = hit.id === "index" ? "" : `${hit.id}/`;
      node.url = `/docs/${slash}${hash ? `#${hash}` : ""}`;
    });
  };
}
