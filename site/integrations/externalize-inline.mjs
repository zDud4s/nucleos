import { createHash } from "node:crypto";
import { mkdirSync, readFileSync, readdirSync, statSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

function walk(dir) {
  const out = [];
  for (const name of readdirSync(dir)) {
    const p = join(dir, name);
    if (statSync(p).isDirectory()) out.push(...walk(p));
    else if (p.endsWith(".html")) out.push(p);
  }
  return out;
}

const SCRIPT = /<script\b([^>]*)>([\s\S]*?)<\/script>/gi;
// An opening tag carrying a double-quoted style attribute. Attribute values here never hold `>`.
const STYLED_TAG = /<([a-zA-Z][\w-]*)((?:\s[^>]*?)?)\sstyle="([^"]*)"([^>]*)>/g;

const hash12 = (text) => createHash("sha256").update(text).digest("hex").slice(0, 12);

/**
 * Makes the built pages acceptable to the shell CSP (`script-src 'self'`, `style-src 'self'`):
 * - every inline classic/module script body moves to `_inline/<sha256-12>.js` (JSON data stays);
 * - every `style="..."` attribute becomes `data-s="<hash>"` plus a rule in `_inline/styles.css`,
 *   because Starlight's own components (Icon, Select, Sidebar) emit them and cannot be told not to.
 */
export default function externalizeInline() {
  return {
    name: "externalize-inline",
    hooks: {
      "astro:build:done": ({ dir }) => {
        const out = fileURLToPath(dir);
        const inlineDir = join(out, "_inline");
        const rules = new Map();

        for (const file of walk(out)) {
          const html = readFileSync(file, "utf8");
          let next = html.replace(SCRIPT, (whole, attrs, body) => {
            if (/\bsrc=/.test(attrs) || !body.trim()) return whole;
            if (/type="application\/(ld\+)?json"/.test(attrs)) return whole;
            const hash = hash12(body);
            mkdirSync(inlineDir, { recursive: true });
            writeFileSync(join(inlineDir, `${hash}.js`), body);
            const type = /type="module"/.test(attrs) ? ' type="module"' : "";
            return `<script${type} src="/docs/_inline/${hash}.js"></script>`;
          });

          let styled = false;
          next = next.replace(STYLED_TAG, (_whole, tag, before, style, after) => {
            const css = style.trim();
            // Search's `display: none` on the shortcut hint is reset by script (`style.display = ''`),
            // which a stylesheet rule would defeat; the hint is simply left visible.
            if (/^display:\s*none;?$/.test(css)) return `<${tag}${before}${after}>`;
            const id = hash12(css);
            rules.set(id, css);
            styled = true;
            return `<${tag}${before} data-s="${id}"${after}>`;
          });
          if (styled) {
            next = next.replace("</head>", '<link rel="stylesheet" href="/docs/_inline/styles.css"></head>');
          }
          if (next !== html) writeFileSync(file, next);
        }

        if (rules.size > 0) {
          mkdirSync(inlineDir, { recursive: true });
          const css = [...rules]
            .map(([id, body]) => `[data-s="${id}"]{${body.replace(/;$/, "")}}`)
            .join("\n");
          writeFileSync(join(inlineDir, "styles.css"), `${css}\n`);
        }
      },
    },
  };
}
