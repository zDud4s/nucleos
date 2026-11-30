import { defineCollection } from "astro:content";
import { glob } from "astro/loaders";
import { docsSchema } from "@astrojs/starlight/schema";
import { entries } from "./manifest.mjs";

const bySource = new Map(entries.map((e) => [e.source, e]));
const byId = new Map(entries.map((e) => [e.id, e]));

const inner = glob({
  base: "..",
  pattern: ["docs/use/**/*.md", "docs/develop/**/*.md", ...entries.map((e) => e.source)],
  generateId: ({ entry }) => {
    const path = entry.split("\\").join("/");
    const listed = bySource.get(path);
    if (listed) return listed.id;
    return path.replace(/^docs\//, "").replace(/\.md$/, "");
  },
});

// Root files carry no frontmatter: the manifest title is the default, real frontmatter wins.
const loader = {
  ...inner,
  load: (ctx: any) =>
    inner.load({
      ...ctx,
      parseData: (props: any) =>
        ctx.parseData({
          ...props,
          data: { title: byId.get(props.id)?.title, ...props.data },
        }),
    }),
};

export const collections = {
  docs: defineCollection({ loader, schema: docsSchema() }),
};
