// The radial picture as data: what `layoutRadial` returns.
import type { LivingProject, LivingRun, LivingTop } from "../types";
import type { Point } from "./base";
import type { Counts } from "./counts";
import type { Geo } from "./geometry";

export type Level = "daemon" | "project" | "top" | "sub" | "tree" | "branch" | "leaf" | "idle";

export interface Fold {
  agents: number;
  testing: number;
  stuck: number;
  waiting: number;
  working: number;
}

export interface Mark {
  id: string;
  level: Level;
  kind: string;
  x: number;
  y: number;
  parent: string | null;
  pk?: string | null;
  name: string;
  state: string;
  stuck?: boolean;
  run?: number;
  counts?: Counts;
  quiet?: number;
  corner?: number | null;
  nr?: number;
  testing?: LivingTop | null;
  /* rows outside the hexagon */
  path?: Point[];
  own?: number;
  side?: number;
  row?: number;
  x0?: number;
  size?: number;
  pitch?: number;
  bare?: boolean;
  /* work */
  tid?: string;
  bid?: string;
  text?: string;
  hint?: string;
  since?: number | null;
  agents?: number;
  tests?: number;
  done?: number;
  runs?: LivingRun[];
  u?: number;
  count?: number;
  names?: string[] | null;
  folded?: Fold;
  agentIds?: string[];
}

export interface Trunk {
  pk: string;
  pts: Point[];
  busy: boolean;
}

export interface Radial {
  marks: Mark[];
  by: Map<string, Mark>;
  /** The projects with something on them. */
  sectors: LivingProject[];
  full: boolean;
  trunks: Trunk[];
  free: number[];
  total: Counts;
}

/** The mark list being built. */
export class Marks {
  marks: Mark[] = [];
  by = new Map<string, Mark>();
  trunks: Trunk[] = [];
  readonly g: Geo;
  constructor(g: Geo) {
    this.g = g;
  }
  add(m: Mark) {
    this.marks.push(m);
    this.by.set(m.id, m);
    return m;
  }
  at(m: Omit<Mark, "x" | "y">, p: Point) {
    return this.add({ ...m, x: p[0], y: p[1] });
  }
}

export interface Active {
  p: LivingProject;
  pm: Mark;
  pl: { x: number; y: number; k: number | null; r: number };
  mine: LivingTop[];
  ts: { agents: number; tests: number; state: string }[];
  best: number[];
}

