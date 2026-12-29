// A picture as shapes another picture can take over, for the morph between the two.
import type { Point } from "./base";

export interface Shapes {
  nodes: Map<string, { x: number; y: number; r: number; rgb: string }>;
  lines: Map<string, { pts: Point[]; rgb: string; a: number; w: number }>;
}
