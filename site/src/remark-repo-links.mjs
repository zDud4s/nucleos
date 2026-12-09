import { statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { DOCS_BASE, REPO_BRANCH, REPO_URL, entries, idFor, slugFor } from "./manifest.mjs";

const bySource = new Map(entries.map((e) => [e.source, e]));
const repoRoot = path.resolve(path.dirname(fileURLToPath(import.meta.url)), "..", "..");

// Pages authored under docs/: the landing page and the Use / Develop sections.
const DOCS_PAGE = /^docs\/(index\.md|(use|develop)\/.+\.md)$/;
const EXTERNAL = /^([a-z][a-z0-9+.-]*:|#|\/)/i;

function plainText(node) {
  if (node.value) return node.value;
  return (node.children ?? []).map(plainText).join("");
}

// Repo-relative path of the markdown file being processed.
function repoRelative(file) {
  return path.relative(repoRoot, file.path).split(path.sep).join("/");
}

function isDirectory(repoPath, hadSlash) {
  if (hadSlash) return true;
  try {
    return statSync(path.join(repoRoot, repoPath)).isDirectory();
  } catch {
    return false;
  }
}

/**
 * Maps a repo-relative link written in `fromSource` to its site URL: a `/docs/` page when the
 * target is in the manifest, otherwise an absolute repository URL. Returns null to leave it.
 */
function resolveLink(url, fromSource) {
  if (EXTERNAL.test(url)) return null;
  const m = /^([^#?]*)([?#].*)?$/.exec(url);
  const target = m?.[1] ?? "";
  const suffix = m?.[2] ?? "";
  if (!target) return null;
  const hadSlash = target.endsWith("/");
  const resolved = path.posix.normalize(
    path.posix.join(path.posix.dirname(fromSource), decodeURIComponent(target)),
  ).replace(/\/$/, "");
  if (resolved.startsWith("..") || resolved === "") return null;

  const hit = bySource.get(resolved);
  const inDocsFolder = DOCS_PAGE.test(resolved);
  if (hit || inDocsFolder) {
    const slug = slugFor(hit ? hit.id : idFor(resolved));
    const slash = slug === "/" ? "" : `${slug}/`;
    const hash = suffix.startsWith("#") ? suffix : "";
    return `${DOCS_BASE}/${slash}${hash}`;
  }
  const kind = isDirectory(resolved, hadSlash) ? "tree" : "blob";
  return `${REPO_URL}/${kind}/${REPO_BRANCH}/${resolved}${suffix}`;
}

// Images are dropped: the shell CSP `img-src` blocks external ones, and repo-relative ones are
// not part of the site. The one exception is an image the site itself serves, written as an
// absolute `/docs/...` path (a file under site/public/).
const IMAGE_TYPES = new Set(["image", "imageReference"]);
const isSiteImage = (node) => node.type === "image" && typeof node.url === "string" && node.url.startsWith(`${DOCS_BASE}/`);

function rewriteChildren(node, fromSource) {
  if (!node.children) return;
  const kept = [];
  for (const child of node.children) {
    if (IMAGE_TYPES.has(child.type) && !isSiteImage(child)) continue;
    rewriteChildren(child, fromSource);
    if (child.type === "link" && child.children.length === 0) continue;
    if (child.type === "paragraph" && child.children.length === 0 && node.type !== "listItem") continue;
    if (child.type === "link" && typeof child.url === "string") {
      child.url = resolveLink(child.url, fromSource) ?? child.url;
    } else if (child.type === "definition" && typeof child.url === "string") {
      child.url = resolveLink(child.url, fromSource) ?? child.url;
    } else if (child.type === "html" && typeof child.value === "string") {
      child.value = rewriteHtml(child.value, fromSource);
    }
    kept.push(child);
  }
  node.children = kept;
}

function rewriteHtml(html, fromSource) {
  return html
    .replace(/<img\b(?:"[^"]*"|'[^']*'|[^>"'])*>/gi, "")
    .replace(/(<a\b[^>]*?\shref=)(?:"([^"]*)"|'([^']*)')/gi, (whole, pre, dq, sq) => {
      const to = resolveLink(dq ?? sq, fromSource);
      if (!to) return whole;
      return dq !== undefined ? `${pre}"${to}"` : `${pre}'${to}'`;
    });
}

export default function remarkRepoLinks() {
  return (tree, file) => {
    const source = repoRelative(file);
    const self = bySource.get(source);

    // starlight-links-validator derives a page's identity from its path under
    // src/content/docs; files read in place from the repo root need the slug stated.
    const isDocsFolder = DOCS_PAGE.test(source);
    const frontmatter = file.data?.astro?.frontmatter;
    if (frontmatter && (self || isDocsFolder)) frontmatter.slug = slugFor(idFor(source));

    if (self) {
      const idx = (tree.children ?? []).findIndex((n) => n.type === "heading" && n.depth === 1);
      if (idx !== -1 && plainText(tree.children[idx]).trim() === self.title) {
        tree.children.splice(idx, 1);
      }
    }

    rewriteChildren(tree, source);
  };
}
