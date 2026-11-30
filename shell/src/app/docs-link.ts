/**
 * The bridge to the bundled documentation site (`/docs/`, staged by `scripts/stage-docs.mjs`).
 *
 * The site is optional at build time, so the shell asks once whether it is there: the stage script
 * writes `docs/bundled.json` = `{"docs":1}` only when it copied the site in.
 */

let cached: Promise<boolean> | null = null;

/**
 * Whether the docs are bundled. One fetch per page load; true only for an OK response that parses
 * to `{docs: 1}`. Vite dev and the shell fallback answer HTML and a gateway miss answers 404, all
 * false. Never throws.
 */
export function docsAvailable(): Promise<boolean> {
  cached ??= fetch("/docs/bundled.json")
    .then(async (response) => {
      if (!response.ok) return false;
      const marker: unknown = JSON.parse(await response.text());
      return (
        typeof marker === "object" && marker !== null && (marker as { docs?: unknown }).docs === 1
      );
    })
    .catch(() => false);
  return cached;
}

/** Forget the cached answer. For tests. */
export function resetDocsAvailable(): void {
  cached = null;
}

/**
 * `/docs/<page>?theme=<theme>`; `page` is like `use/remote-access/`. A page that could leave the
 * docs tree (`..`, `//`, `:`, a leading `/`) gives the docs home instead.
 */
export function docsUrl(page: string, theme: "light" | "dark"): string {
  const safe =
    page.includes("..") || page.includes("//") || page.includes(":") || page.startsWith("/")
      ? ""
      : page;
  return `/docs/${safe}?theme=${theme}`;
}
