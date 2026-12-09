// Tracked markdown pulled into the site in place. `source` is repo-relative; `id` is the page
// slug under /docs/. Only files that exist in a clean clone belong here.
export const entries = [
  { source: "README.md", id: "use/overview", title: "Overview", section: "use" },
  { source: "docs/use/projects.md", id: "use/projects", title: "Projects", section: "use" },
  { source: "docs/use/autopilot.md", id: "use/autopilot", title: "Autopilot", section: "use" },
  { source: "docs/use/teams.md", id: "use/teams", title: "Teams, councils and the fleet", section: "use" },
  { source: "docs/use/communication.md", id: "use/communication", title: "Communication", section: "use" },
  { source: "docs/use/knowledge.md", id: "use/knowledge", title: "Knowledge", section: "use" },
  { source: "docs/use/integrations.md", id: "use/integrations", title: "Integrations", section: "use" },
  { source: "docs/use/configuration.md", id: "use/configuration", title: "Configuration", section: "use" },
  { source: "REMOTE_ACCESS.md", id: "use/remote-access", title: "Remote access", section: "use" },
  { source: "PLATFORM_SUPPORT.md", id: "use/platform-support", title: "Platform support", section: "use" },
  { source: "docs/use/troubleshooting.md", id: "use/troubleshooting", title: "Troubleshooting", section: "use" },
  { source: "docs/develop/architecture.md", id: "develop/architecture", title: "Architecture", section: "develop" },
  { source: "docs/develop/lifecycle.md", id: "develop/lifecycle", title: "Lifecycle of work", section: "develop" },
  { source: "docs/develop/extending.md", id: "develop/extending", title: "Extending NucleOS", section: "develop" },
  { source: "THREAT_MODEL.md", id: "develop/threat-model", title: "Threat model", section: "develop" },
  { source: "CONTRIBUTING.md", id: "develop/contributing", title: "Contributing", section: "develop" },
  { source: "RELEASING.md", id: "develop/releasing", title: "Releasing", section: "develop" },
  { source: "core/MODULE_MAP.md", id: "develop/module-map", title: "Module map", section: "develop" },
  { source: "shell/README.md", id: "develop/shell", title: "Shell", section: "develop" },
  { source: "shell/DESIGN.md", id: "develop/design-system", title: "Design system", section: "develop" },
  { source: "core/AGENTS.md", id: "develop/agents-core", title: "Core invariants", section: "develop" },
];

// Deferred, not included: PRODUCT.md, the root DESIGN.md, the root and sidecars/ AGENTS.md,
// CLAUDE.md and the ignored docs/*.md are local-only by owner rule and absent from a clean clone.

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

/** Sidebar link items of a section: its index page, then the manifest pages in manifest order. */
export function sidebarItems(section) {
  return [`${section}/index`, ...entries.filter((e) => e.section === section).map((e) => e.id)].map(
    (slug) => (slug.endsWith("/index") ? { slug, label: "Introduction" } : { slug }),
  );
}
