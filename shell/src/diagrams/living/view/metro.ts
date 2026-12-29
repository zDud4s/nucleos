// Types of the metro picture: one line per tree (project), per branch (tree), or one branch closer.
import type { Point } from "./base";
import type { Shapes } from "./shapes";
import type { Box } from "./text";

export type SegmentKind = "T" | "B" | "F" | "W";
export type Period = [number, number, SegmentKind];

export interface Station {
  t: number;
  kind: string;
  what?: string;
  dur?: number;
  running?: boolean;
  result?: string;
  red?: boolean;
  orange?: boolean;
}

export interface Lane {
  key: string;
  name: string;
  kid?: string;
  tid?: string;
  agent?: boolean;
  ended?: boolean;
  trunk?: boolean;
  merged?: boolean;
  done?: boolean;
  running?: boolean;
  stuck?: boolean;
  /** Its records are not all read: no idle stretch is drawn. */
  partial?: boolean;
  t0: number | null;
  t1?: number;
  periods: Period[];
  stations: Station[];
  bad?: [number, number] | null;
  parent?: string | null;
  state: string;
  hint?: string;
  /* after the window is cut */
  last?: number;
  from?: number | null;
  pre?: boolean;
  earlier?: number;
}

/** A badge on a line: one or more stations too close to be told apart. */
export interface Badge {
  x: number;
  y: number;
  items: Station[];
  shown: Station[];
  start: boolean;
  lane: string;
  name: string;
  red: boolean;
  orange: boolean;
  gone?: boolean;
}

export interface DrawnLane extends Lane {
  y: number;
  py: number;
  xa: number;
  xb: number;
  start: number;
  end: number;
  solidTo: number;
  full: boolean;
  rise: Point[];
  fall: Point[];
  stem?: Point[];
  rgb: string;
  pts: Point[];
  yAt: (x: number) => number;
  notStarted: boolean;
  marks: Badge[];
}

export interface Fold {
  key: "fold";
  fold: true;
  name: string;
  items: Lane[];
  next: number;
  state: string;
  y: number;
  xa: number;
  end: number;
}

export type MetroLevel = "none" | "project" | "tree" | "branch";

export type Model =
  | { level: "none"; now: number }
  | { level: "project" | "tree" | "branch"; now: number; trunk: Lane; lanes: Lane[]; ws?: number | null };

export interface Part {
  a: number;
  b: number;
  gap?: number;
  xa: number;
  xb: number;
}

export interface Axis {
  X: (t: number) => number;
  parts: Part[];
  BREAK: number;
}

export interface Metro {
  model: Model;
  lanes: DrawnLane[];
  ticks: { t: number; x: number; text: string }[];
  parts: Part[];
  shapes: Shapes;
  fold: Fold | null;
  gap: number;
  x0: number;
  x1: number;
  labelW: number;
  axisY: number;
  top: number;
  axis: Axis | null;
  older: number;
  page: number;
  pages: number;
  trunkY: number;
  /** Where each name was painted, for the pointer; filled by the paint. */
  names: { lane: string; x: number; y: number; w: number; h: number }[];
  notes: (Box & { text: string })[];
}

export type MetroHit =
  | { lane: string; mark: Badge; l: DrawnLane; entry?: false }
  | { lane: string; l: DrawnLane; entry?: boolean; mark?: undefined }
  | { lane: "fold"; l: Fold; mark?: undefined; entry?: false };
