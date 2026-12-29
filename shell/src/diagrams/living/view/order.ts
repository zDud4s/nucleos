// The places on the hexagon stay put: a project keeps the order it was first seen in.
const KEY = "nucleos-logo-order";

const hash = (s: string) => {
  let h = 2166136261;
  for (const c of s) h = Math.imul(h ^ c.codePointAt(0)!, 16777619) >>> 0;
  return h.toString(36);
};

export class Order {
  private mem: string[] | null = null;

  sort<T extends { key: string; name: string }>(projects: readonly T[]): T[] {
    let mem = this.mem;
    if (!mem) {
      try {
        const kept: unknown = JSON.parse(localStorage.getItem(KEY) ?? "[]");
        mem = Array.isArray(kept) ? (kept as string[]) : [];
      } catch {
        mem = [];
      }
    }
    const byName = [...projects].sort((a, b) => a.name.localeCompare(b.name));
    let added = false;
    for (const p of byName)
      if (!mem.includes(hash(p.key))) {
        mem.push(hash(p.key));
        added = true;
      }
    this.mem = mem;
    if (added)
      try {
        localStorage.setItem(KEY, JSON.stringify(mem));
      } catch {
        // storage refused: the order holds for this mount only
      }
    return [...projects].sort((a, b) => mem.indexOf(hash(a.key)) - mem.indexOf(hash(b.key)));
  }
}
