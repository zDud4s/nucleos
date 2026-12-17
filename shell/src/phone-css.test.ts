// @vitest-environment node
//
// Guards the phone CSS rules (spec R9.1, rules 1-6). The CSS is read as text and walked by a small
// tokenizer: comments are stripped, then braces are tracked one character at a time so every rule
// knows the `@media` conditions around it. Nothing is matched with a regex across blocks.
import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";

const SRC = dirname(fileURLToPath(import.meta.url));
const allow = JSON.parse(readFileSync(join(SRC, "phone-css.allow.json"), "utf8")) as { entries: AllowEntry[] };

type Rule = { file: string; selector: string; decls: string; media: string[] };
type Decl = { prop: string; value: string };
type AllowEntry = { rule: number; file: string; selector: string; reason: string };

const allowed = allow.entries;
const used = new Set<AllowEntry>();

function isAllowed(rule: number, file: string, selector: string): boolean {
  const hit = allowed.find((e) => e.rule === rule && e.file === file && e.selector === selector);
  if (hit) used.add(hit);
  return hit !== undefined;
}

function stripComments(src: string): string {
  let out = "";
  let i = 0;
  while (i < src.length) {
    if (src[i] === "/" && src[i + 1] === "*") {
      const end = src.indexOf("*/", i + 2);
      i = end === -1 ? src.length : end + 2;
    } else {
      out += src[i];
      i += 1;
    }
  }
  return out;
}

type Frame = { kind: "media" | "at" | "rule"; cond: string; rule?: Rule };

/** Every style rule with the `@media` conditions it sits inside, outermost first. */
export function parseCss(file: string, source: string): Rule[] {
  const css = stripComments(source);
  const rules: Rule[] = [];
  const stack: Frame[] = [];
  let buf = "";
  for (const ch of css) {
    const top = stack[stack.length - 1];
    if (ch === "{") {
      const prelude = buf.trim();
      buf = "";
      if (prelude.startsWith("@media")) {
        stack.push({ kind: "media", cond: prelude.slice("@media".length).trim() });
      } else if (prelude.startsWith("@")) {
        stack.push({ kind: "at", cond: prelude });
      } else {
        const rule: Rule = {
          file,
          selector: prelude.replace(/\s+/g, " "),
          decls: "",
          media: stack.filter((f) => f.kind === "media").map((f) => f.cond),
        };
        rules.push(rule);
        stack.push({ kind: "rule", cond: prelude, rule });
      }
    } else if (ch === "}") {
      const frame = stack.pop();
      if (frame?.kind === "rule" && frame.rule) frame.rule.decls += buf;
      buf = "";
    } else if (ch === ";" && top && top.kind !== "rule") {
      buf = ""; // an at-rule statement such as @import
    } else if (ch === ";" && !top) {
      buf = "";
    } else {
      buf += ch;
    }
  }
  return rules;
}

/** Splits a declaration block on `;` outside parentheses and quotes. */
export function declarations(body: string): Decl[] {
  const out: Decl[] = [];
  let depth = 0;
  let quote = "";
  let cur = "";
  const flush = () => {
    const at = cur.indexOf(":");
    if (at > 0) out.push({ prop: cur.slice(0, at).trim().toLowerCase(), value: cur.slice(at + 1).trim() });
    cur = "";
  };
  for (const ch of body) {
    if (quote) {
      if (ch === quote) quote = "";
      cur += ch;
    } else if (ch === '"' || ch === "'") {
      quote = ch;
      cur += ch;
    } else if (ch === "(") {
      depth += 1;
      cur += ch;
    } else if (ch === ")") {
      depth -= 1;
      cur += ch;
    } else if (ch === ";" && depth === 0) {
      flush();
    } else {
      cur += ch;
    }
  }
  flush();
  return out;
}

function cssFiles(dir: string, out: string[] = []): string[] {
  for (const name of readdirSync(dir)) {
    const full = join(dir, name);
    if (statSync(full).isDirectory()) {
      if (name === "node_modules") continue;
      cssFiles(full, out);
    } else if (name.endsWith(".css")) {
      out.push(full);
    }
  }
  return out;
}

function excluded(rel: string): boolean {
  return (
    rel.startsWith("preview/") ||
    rel.includes("preview/waiting-proto/") ||
    rel.includes("/fonts/") ||
    rel.startsWith("fonts/") ||
    rel.endsWith("fonts.css")
  );
}

const files = cssFiles(SRC)
  .map((full) => ({ full, rel: relative(SRC, full).replace(/\\/g, "/") }))
  .filter(({ rel }) => !excluded(rel));
const rules: Rule[] = files.flatMap(({ full, rel }) => parseCss(rel, readFileSync(full, "utf8")));

const PHONE = /pointer:\s*coarse|max-width:\s*40rem/;
const inPhoneBlock = (r: Rule) => r.media.some((m) => PHONE.test(m));
const inMinWidthQuery = (r: Rule) => r.media.some((m) => m.includes("min-width"));

/** A plain length in px, or null for anything that is not a fixed length (min(), var(), %, auto...). */
function fixedPx(value: string): number | null {
  const m = /^(\d*\.?\d+)(px|rem|em)$/.exec(value.trim());
  if (!m) return null;
  const n = Number(m[1]);
  return m[2] === "px" ? n : n * 16;
}

describe("phone CSS rules", () => {
  it("reads the stylesheets", () => {
    expect(files.length).toBeGreaterThan(10);
    expect(rules.length).toBeGreaterThan(500);
  });

  it("rule 1: no fixed width or min-width above 360px outside a min-width media query", () => {
    const bad: string[] = [];
    for (const r of rules) {
      if (inMinWidthQuery(r)) continue;
      for (const d of declarations(r.decls)) {
        if (d.prop !== "width" && d.prop !== "min-width") continue;
        const px = fixedPx(d.value);
        if (px !== null && px > 360 && !isAllowed(1, r.file, r.selector)) {
          bad.push(`${r.file}: ${r.selector} { ${d.prop}: ${d.value} }`);
        }
      }
    }
    expect(bad).toEqual([]);
  });

  it("rule 2: no 100vh or 100svh in a layout layer unless 100dvh follows it as the progressive step", () => {
    const bad: string[] = [];
    for (const r of rules) {
      const decls = declarations(r.decls);
      decls.forEach((d, i) => {
        if (!/(^|[^\d.])100s?vh\b/.test(d.value)) return;
        const svh = /100svh\b/.test(d.value);
        const paired = decls.slice(i + 1).some((n) => n.prop === d.prop && /100dvh\b/.test(n.value));
        if ((svh || !paired) && !isAllowed(2, r.file, r.selector)) {
          bad.push(`${r.file}: ${r.selector} { ${d.prop}: ${d.value} }`);
        }
      });
    }
    expect(bad).toEqual([]);
  });

  it("rule 3: input, textarea and select in a phone or coarse block are at least 1rem", () => {
    const bad: string[] = [];
    let seen = 0;
    for (const r of rules) {
      if (!inPhoneBlock(r)) continue;
      if (!/(^|[^\w-])(input|textarea|select)(?![\w-])/.test(r.selector)) continue;
      for (const d of declarations(r.decls)) {
        if (d.prop !== "font-size") continue;
        seen += 1;
        const v = d.value.replace(/\s*!important$/, "").trim();
        const px = fixedPx(v);
        const ok = /^max\(\s*1rem\b/.test(v) || (px !== null && px >= 16);
        if (!ok && !isAllowed(3, r.file, r.selector)) bad.push(`${r.file}: ${r.selector} { font-size: ${d.value} }`);
      }
    }
    expect(bad).toEqual([]);
    expect(seen).toBeGreaterThan(0);
  });

  it("rule 4: the phone or coarse block defines a minimum touch target", () => {
    const targets = rules.filter(
      (r) =>
        inPhoneBlock(r) &&
        declarations(r.decls).some(
          (d) => d.prop === "min-height" && (/^var\(--hit-min\b/.test(d.value) || fixedPx(d.value) === 44),
        ),
    );
    expect(targets.length).toBeGreaterThan(0);
    const tokens = rules.filter(
      (r) =>
        r.file === "tokens.css" &&
        r.media.some((m) => /pointer:\s*coarse/.test(m)) &&
        declarations(r.decls).some((d) => d.prop === "--hit-min" && d.value === "2.75rem"),
    );
    expect(tokens.length).toBe(1);
  });

  it("rule 5: app/phone/phone.css holds only @media rules (when the file exists)", () => {
    const path = join(SRC, "app", "phone", "phone.css");
    if (!existsSync(path)) return;
    const loose = parseCss("app/phone/phone.css", readFileSync(path, "utf8")).filter((r) => r.media.length === 0);
    expect(loose.map((r) => r.selector)).toEqual([]);
  });

  it("rule 6: nothing in remote/ listens to unload or beforeunload", () => {
    const dir = join(SRC, "remote");
    const bad: string[] = [];
    const walk = (d: string) => {
      for (const name of readdirSync(d)) {
        const full = join(d, name);
        if (statSync(full).isDirectory()) {
          walk(full);
        } else if (/\.(ts|tsx|js|jsx)$/.test(name) && !/\.test\./.test(name)) {
          const code = stripComments(readFileSync(full, "utf8"))
            .split("\n")
            .filter((line) => !line.trim().startsWith("//"))
            .join("\n");
          if (/\b(before)?unload\b/.test(code)) bad.push(relative(SRC, full).replace(/\\/g, "/"));
        }
      }
    };
    if (existsSync(dir)) walk(dir);
    expect(bad).toEqual([]);
  });

  it("the allow list has a reason on every entry and no stale entry", () => {
    // The rule tests above ran first and marked what they used.
    for (const e of allowed) {
      expect(e.reason.length).toBeGreaterThan(10);
      expect(used.has(e), `${e.file} ${e.selector} (rule ${e.rule}) matches nothing`).toBe(true);
    }
  });
});
