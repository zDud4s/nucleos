/**
 * The bridge to the bundled documentation site (`/docs/`, staged by `scripts/stage-docs.mjs`).
 *
 * The site is optional at build time, so the shell asks once whether it is there: the stage script
 * writes `docs/bundled.json` = `{"docs":1}` only when it copied the site in.
 */

let cached: Promise<boolean> | null = null;
let known: boolean | null = null;

/**
 * Whether the docs are bundled. One fetch per page load; true only for an OK response that parses
 * to `{docs: 1}`. Vite dev and the shell fallback answer HTML and a gateway miss answers 404, all
 * false. Never throws.
 */
export function docsAvailable(): Promise<boolean> {
  if (cached === null) {
    const probe: Promise<boolean> = fetch("/docs/bundled.json")
      .then(async (response) => {
        if (!response.ok) return false;
        const marker: unknown = JSON.parse(await response.text());
        return (
          typeof marker === "object" && marker !== null && (marker as { docs?: unknown }).docs === 1
        );
      })
      .catch(() => false)
      .then((answer) => {
        if (cached === probe) known = answer;
        return answer;
      });
    cached = probe;
  }
  return cached;
}

/** The settled answer, or null while the probe is unfinished (or never started). Synchronous. */
export function docsKnown(): boolean | null {
  return known;
}

/** Kick the probe off at startup so the answer is cached before any popup opens. */
export function startDocsProbe(): void {
  void docsAvailable();
}

/** Forget the cached answer. For tests. */
export function resetDocsAvailable(): void {
  cached = null;
  known = null;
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
