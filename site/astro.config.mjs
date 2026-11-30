import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";
import starlightLinksValidator from "starlight-links-validator";
import { unified } from "@astrojs/markdown-remark";
import externalizeInline from "./integrations/externalize-inline.mjs";
import remarkRepoLinks from "./src/remark-repo-links.mjs";
import { DOCS_BASE } from "./src/manifest.mjs";

export default defineConfig({
  base: DOCS_BASE,
  trailingSlash: "always",
  build: { format: "directory", inlineStylesheets: "never" },
  vite: { build: { assetsInlineLimit: 0 } },
  markdown: { processor: unified({ remarkPlugins: [remarkRepoLinks] }) },
  integrations: [
    starlight({
      title: "NucleOS",
      defaultLocale: "root",
      locales: { root: { label: "English", lang: "en" } },
      sidebar: [
        { label: "Use", items: [{ autogenerate: { directory: "use" } }] },
        { label: "Develop", items: [{ autogenerate: { directory: "develop" } }] },
      ],
      plugins: [starlightLinksValidator()],
    }),
    externalizeInline(),
  ],
});
