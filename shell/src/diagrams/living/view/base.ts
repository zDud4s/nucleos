// Small things every part of the drawing shares.
export const clamp = (v: number, a: number, b: number) => Math.max(a, Math.min(b, v));
export const lerp = (a: number, b: number, u: number) => a + (b - a) * u;
export const ease = (t: number) => (t < 0.5 ? 4 * t * t * t : 1 - Math.pow(-2 * t + 2, 3) / 2);

export const TEAL = "62,218,236";
export const ORANGE = "240,144,60";
export const GREY = "154,164,175";
export const D = Math.PI / 180;

export type Point = [number, number];

export const plural = (n: number, w: string) => n + " " + w + (n === 1 ? "" : "s");
export const oldness = (s: number) =>
  s < 120 ? Math.round(s) + " s" : s < 7200 ? Math.floor(s / 60) + " min" : Math.floor(s / 3600) + " h";

/** The feed writes -1 for "at this moment". */
export function unmark(x: unknown, now: number): unknown {
  if (x === -1) return now;
  if (Array.isArray(x)) return x.map((v) => unmark(v, now));
  if (x && typeof x === "object") return Object.fromEntries(Object.entries(x).map(([k, v]) => [k, unmark(v, now)]));
  return x;
}
