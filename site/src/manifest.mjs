// Tracked markdown pulled into the site in place. `source` is repo-relative; `id` is the page
// slug under /docs/. Only files that exist in a clean clone belong here.
export const entries = [
  { source: "README.md", id: "index", title: "NucleOS", section: "use" },
  { source: "REMOTE_ACCESS.md", id: "use/remote-access", title: "Remote access", section: "use" },
  { source: "PLATFORM_SUPPORT.md", id: "use/platform-support", title: "Platform support", section: "use" },
  { source: "THREAT_MODEL.md", id: "use/threat-model", title: "Threat model", section: "use" },
  { source: "CONTRIBUTING.md", id: "develop/contributing", title: "Contributing", section: "develop" },
  { source: "RELEASING.md", id: "develop/releasing", title: "Releasing", section: "develop" },
  { source: "core/MODULE_MAP.md", id: "develop/module-map", title: "Module map", section: "develop" },
  { source: "core/AGENTS.md", id: "develop/core-invariants", title: "Core invariants", section: "develop" },
  { source: "shell/README.md", id: "develop/shell", title: "Shell", section: "develop" },
  { source: "shell/DESIGN.md", id: "develop/shell-design", title: "Shell design", section: "develop" },
];

// Where the docs live in the site (Astro `base`) and where the repository lives. Markdown links
// that point outside the manifest become absolute links under REPO_URL.
export const DOCS_BASE = "/docs";
export const REPO_URL = "https://github.com/zDud4s/nucleos";
export const REPO_BRANCH = "master";

const bySource = new Map(entries.map((e) => [e.source, e]));

/** Collection id of a repo-relative markdown source (manifest id, or `use/...` / `develop/...`). */
export function idFor(source) {
  const path = source.split("\\").join("/");
  const listed = bySource.get(path);
  if (listed) return listed.id;
  return path.replace(/^docs\//, "").replace(/\.md$/, "");
}

/** Frontmatter slug for an id: `index` is the site root, `<dir>/index` the folder root. */
export function slugFor(id) {
  if (id === "index") return "/";
  return id.replace(/\/index$/, "");
}
