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

const SCRIPT_ELEMENT = /(<script\b[\s\S]*?<\/script>)/gi;
const SCRIPT_PARTS = /^<script\b((?:"[^"]*"|'[^']*'|[^>"'])*)>([\s\S]*?)<\/script>$/i;
// One attribute: name, then optionally `=` and a double-quoted, single-quoted or unquoted value.
const ATTR = /([^\s"'<>\/=]+)(?:\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s"'=<>`]+)))?/g;
// An opening tag. Quoted values may hold `>`.
const OPEN_TAG =
  /<([a-zA-Z][\w:-]*)((?:\s+[^\s"'<>\/=]+(?:\s*=\s*(?:"[^"]*"|'[^']*'|[^\s"'=<>`]+))?)*)\s*(\/?)>/g;

const hash12 = (text) => createHash("sha256").update(text).digest("hex").slice(0, 12);
const DATA_TYPES = /^(application\/(ld\+)?json|importmap|speculationrules)$/i;

function parseAttrs(text) {
  const attrs = [];
  for (const m of text.matchAll(ATTR)) {
    attrs.push({ raw: m[0], name: m[1].toLowerCase(), value: m[2] ?? m[3] ?? m[4] ?? null });
  }
  return attrs;
}

const decode = (s) =>
  s
    .replace(/&quot;/g, '"')
    .replace(/&#0*39;|&apos;/g, "'")
    .replace(/&lt;/g, "<")
    .replace(/&gt;/g, ">")
    .replace(/&amp;/g, "&");

/**
 * Rewrites one page so it satisfies the shell CSP (`script-src 'self'`, `style-src 'self'`).
 * `ctx` collects what must be written next to the pages: `scripts` (hash -> body), `rules`
 * (hash -> css) and `reveal` (some element was hidden by an inline `display: none`).
 * `ctx.base` is the Astro base path (no trailing slash).
 */
export function rewriteHtml(html, ctx) {
  const asset = (name) => `${ctx.base}/_inline/${name}`;
  let usesRules = false;
  let usesReveal = false;

  const parts = html.split(SCRIPT_ELEMENT).map((segment, i) => {
    if (i % 2 === 1) return externalizeScript(segment, ctx, asset);
    return segment.replace(OPEN_TAG, (whole, tag, attrText, close) => {
      const attrs = parseAttrs(attrText);
      const style = attrs.find((a) => a.name === "style");
      if (!style) return whole;
      const css = decode(style.value ?? "").trim().replace(/;$/, "");
      let extra;
      if (/^display:\s*none$/i.test(css)) {
        // Hidden until script reveals it: `reveal.js` removes the attribute, which is what the
        // original inline style's `style.display = ''` amounted to.
        extra = ' data-js-show=""';
        usesReveal = true;
      } else {
        const id = hash12(css);
        ctx.rules.set(id, css);
        extra = ` data-s="${id}"`;
        usesRules = true;
      }
      const kept = attrs.filter((a) => a !== style).map((a) => ` ${a.raw}`);
      return `<${tag}${kept.join("")}${extra}${close ? " /" : ""}>`;
    });
  });

  let next = parts.join("");
  let head = "";
  if (usesRules || usesReveal) head += `<link rel="stylesheet" href="${asset("styles.css")}">`;
  if (usesReveal) {
    ctx.reveal = true;
    head += `<script src="${asset("reveal.js")}" defer></script>`;
  }
  if (head) next = next.replace("</head>", `${head}</head>`);
  return next;
}

function externalizeScript(element, ctx, asset) {
  const m = SCRIPT_PARTS.exec(element);
  if (!m) return element;
  const attrs = parseAttrs(m[1]);
  const body = m[2];
  if (attrs.some((a) => a.name === "src") || !body.trim()) return element;
  const type = attrs.find((a) => a.name === "type")?.value ?? "";
  if (DATA_TYPES.test(type.trim())) return element;
  const hash = hash12(body);
  ctx.scripts.set(hash, body);
  const kept = attrs.map((a) => ` ${a.raw}`).join("");
  return `<script${kept} src="${asset(`${hash}.js`)}"></script>`;
}

// Doubled attribute selector so each rule beats any single-class rule, as the inline style did.
export function styleSheet(rules, reveal) {
  const lines = [...rules].map(([id, body]) => `[data-s="${id}"][data-s="${id}"]{${body}}`);
  if (reveal) lines.push("[data-js-show][data-js-show]{display:none}");
  return `${lines.join("\n")}\n`;
}

export const REVEAL_JS =
  'for (const el of document.querySelectorAll("[data-js-show]")) el.removeAttribute("data-js-show");\n';

/**
 * Moves inline scripts to `_inline/<sha256-12>.js` and turns `style="..."` attributes into
 * `data-s` rules in `_inline/styles.css`, because Starlight's own components (Icon, Select,
 * Sidebar, Search, code blocks) emit them and cannot be told not to.
 */
export default function externalizeInline() {
  let base = "";
  return {
    name: "externalize-inline",
    hooks: {
      "astro:config:done": ({ config }) => {
        base = (config.base ?? "").replace(/\/+$/, "");
      },
      "astro:build:done": ({ dir }) => {
        const out = fileURLToPath(dir);
        const inlineDir = join(out, "_inline");
        const ctx = { base, scripts: new Map(), rules: new Map(), reveal: false };

        for (const file of walk(out)) {
          const html = readFileSync(file, "utf8");
          const next = rewriteHtml(html, ctx);
          if (next !== html) writeFileSync(file, next);
        }

        if (ctx.scripts.size === 0 && ctx.rules.size === 0 && !ctx.reveal) return;
        mkdirSync(inlineDir, { recursive: true });
        for (const [hash, body] of ctx.scripts) writeFileSync(join(inlineDir, `${hash}.js`), body);
        if (ctx.rules.size > 0 || ctx.reveal) {
          writeFileSync(join(inlineDir, "styles.css"), styleSheet(ctx.rules, ctx.reveal));
        }
        if (ctx.reveal) writeFileSync(join(inlineDir, "reveal.js"), REVEAL_JS);
      },
    },
  };
}
