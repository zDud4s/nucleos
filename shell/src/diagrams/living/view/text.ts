// Text measuring and fitting, with a canvas of its own.
import type { Ctx } from "./draw";

export const font = (size: number, weight?: number) => (weight || 400) + " " + size + 'px system-ui,"Segoe UI",sans-serif';

/** `parts` without the ones that do not fit, each left out whole, in `drop` order. */
export function fitParts<T>(parts: readonly T[], fits: (kept: readonly T[]) => boolean, drop: readonly T[] = [...parts].reverse()): T[] {
  let kept = [...parts];
  for (const part of drop) {
    if (!kept.length || fits(kept)) break;
    kept = kept.filter((p) => p !== part);
  }
  return kept;
}

export class Measure {
  private ctx: Ctx = document.createElement("canvas").getContext("2d")!;

  width(s: string, size: number, weight?: number) {
    this.ctx.font = font(size, weight);
    return this.ctx.measureText(s).width;
  }

  cut(s: string, max: number, size: number, weight?: number) {
    if (this.width(s, size, weight) <= max) return s;
    while (s.length > 1 && this.width(s + "…", size, weight) > max) s = s.slice(0, -1);
    return s.trimEnd() + "…";
  }
}

export interface Box {
  x: number;
  y: number;
  w: number;
  h: number;
}
export const overlaps = (a: Box, b: Box) => a.x < b.x + b.w && b.x < a.x + a.w && a.y < b.y + b.h && b.y < a.y + a.h;
