/** Human names for trees and branches, from ids, titles and goals. */

/** The heading of a spec file, when the app has it; the words of the id stand in otherwise. */
export type Headings = (specFile: string) => string | null;

export const noHeadings: Headings = () => null;

const fileOf = (path: string) => path.split(/[\\/]/).pop()!;

/** The headings of the specs the daemon lists, by file name; what only says "this is a design" is left out. */
export function headingsOf(specs: readonly { path: string; title?: string | null }[]): Headings {
  const byFile = new Map<string, string>();
  for (const s of specs) {
    const title = (s.title ?? "").replace(/`/g, "").replace(/\s+[—–-]\s+(desenho|design)$/i, "").trim();
    if (title) byFile.set(fileOf(s.path), title);
  }
  return (file) => byFile.get(fileOf(file)) ?? null;
}

const capital = (s: string) => s.slice(0, 1).toUpperCase() + s.slice(1);

export function foldText(s: string): string {
  return s.toLowerCase().normalize("NFD").replace(/[^a-zA-Z0-9]/g, "");
}

export function words(s: string): string {
  const bare = s
    .replace(/^(tree\/.*\/|spec\/|feat\/|fix\/)/, "")
    .replace(/(^\d{4}-\d{2}-\d{2}-)|(-\d{4}-\d{2}-\d{2}[a-z]?$)|(-design$)/g, "");
  return capital(bare.replace(/[-_]+/g, " ").trim());
}

/** The screen never says "gate". */
export function plain(s: string): string {
  return s
    .replace(/(?<![\p{L}\p{N}_])Gate:/gu, "Checks:")
    .replace(/(?<![\p{L}\p{N}_])Gate(s?)(?![\p{L}\p{N}_])/gu, "Check$1")
    .replace(/(?<![\p{L}\p{N}_])gate(s?)(?![\p{L}\p{N}_])/gu, "check$1");
}

interface Titled {
  title?: string | null;
  goal?: string | null;
  purpose?: string | null;
}

export function nameOf(tree: Titled, tid: string, heading: Headings = noHeadings): string {
  const title = (tree.title ?? "").replace(/`/g, "").replace(/\s+/g, " ").trim();
  const finish = /^Finish spec (\S+)$/.exec(title);
  if (finish) return heading(finish[1] + ".md") || words(finish[1]);
  // A title that is the spec's heading without its accents (or garbled) takes the heading.
  const text = `${title} ${tree.goal} ${tree.purpose}`;
  const refs = [...new Set(text.match(/\d{4}-\d{2}-\d{2}-[\p{L}\p{N}_-]+-design\.md/gu) ?? [])].sort();
  for (const ref of refs) {
    const h = heading(ref);
    if (!h) continue;
    const a = foldText(title.replace(/\ufffd/g, ""));
    const b = foldText(h);
    if (a && b && (b.includes(a) || a.includes(b) || (title.includes("\ufffd") && a.slice(0, 8) === b.slice(0, 8)))) return h;
  }
  let t = title.startsWith(tid) ? title.slice(tid.length).replace(/^[ \-:]+/, "") : title;
  // A title the daemon cut short is whole again in the goal's first line.
  const first = (tree.goal ?? "").split("\n")[0].replace(/`/g, "");
  const whole = /^Fix ticket #?\d+: ([^\n]*)/.exec(first);
  if (whole && t.startsWith("fix: ") && foldText(whole[1]).startsWith(foldText(t.slice(5)))) t = whole[1];
  let ticket: string | null = null;
  const fix = /^Fix ticket #?(\d+):? ?([^\n]*)$/.exec(t);
  if (fix) [ticket, t] = [fix[1], fix[2]];
  t = t.replace(/^fix: /, "");
  const merge = /^(?:merge|landing) (\S+) into (\S+) conflicts/.exec(t);
  if (merge) t = "Merge conflict: " + words(merge[2] === "master" ? merge[1] : merge[2]).toLowerCase();
  t = t
    .replace(/ (?:per the approved spec )?[A-Z]:[/\\][^\n]*$/, "")
    .replace(/^[ .:]+|[ .:]+$/g, "");
  t = capital(t) || words(tid);
  return ticket ? `${t} (ticket ${ticket})` : t;
}
