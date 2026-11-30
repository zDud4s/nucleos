import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";
import starlightLinksValidator from "starlight-links-validator";
import { unified } from "@astrojs/markdown-remark";
import externalizeInline from "./integrations/externalize-inline.mjs";
import remarkRepoLinks from "./src/remark-repo-links.mjs";
import remarkAlerts from "./src/remark-alerts.mjs";
import { DOCS_BASE, sidebarItems } from "./src/manifest.mjs";

export default defineConfig({
  base: DOCS_BASE,
  trailingSlash: "always",
  build: { format: "directory", inlineStylesheets: "never" },
  vite: { build: { assetsInlineLimit: 0 } },
  markdown: { processor: unified({ remarkPlugins: [remarkRepoLinks, remarkAlerts] }) },
  integrations: [
    starlight({
      title: "NucleOS",
      defaultLocale: "root",
      locales: { root: { label: "English", lang: "en" } },
      sidebar: [
        { label: "Use", items: sidebarItems("use") },
        { label: "Develop", items: sidebarItems("develop") },
      ],
      customCss: ["./src/styles/theme.css", "./src/styles/chrome.css"],
      components: {
        Header: "./src/components/Header.astro",
        Sidebar: "./src/components/Sidebar.astro",
        ThemeProvider: "./src/components/ThemeProvider.astro",
        ThemeSelect: "./src/components/ThemeSelect.astro",
      },
      // Synchronous and external (CSP): sets data-theme before the first paint.
      head: [{ tag: "script", attrs: { src: `${DOCS_BASE}/theme.js` } }],
      plugins: [starlightLinksValidator()],
    }),
    externalizeInline(),
  ],
});
