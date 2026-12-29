// The state of one drawing, on one canvas. Everything that was a global of the prototype.
import type { LivingData, LivingFeed, LivingRoute } from "../types";
import { Sprites, type Ctx } from "./draw";
import { newGeo } from "./geometry";
import type { Label } from "./labels";
import type { Radial } from "./marks";
import type { Metro, MetroHit } from "./metro";
import { Order } from "./order";
import type { Pulse } from "./pulses";
import type { Shapes } from "./shapes";
import { Measure } from "./text";

export interface Transition {
  from: Shapes;
  to: Shapes;
  t0: number;
  ms: number;
  fromMetro: boolean;
  toMetro: boolean;
}

export class Engine {
  W = 0;
  H = 0;
  DPR = 1;
  readonly g = newGeo();
  readonly sprites = new Sprites();
  readonly measure = new Measure();
  readonly order = new Order();

  /** The picture, with "now" substituted; kept while later feeds have none. */
  data: LivingData | null = null;
  /** The trees are not read yet. */
  partial = false;
  /** The clock of the latest feed, and when it came. */
  clock = 0;
  got = 0;
  age: number | null = null;
  isDown = false;
  sources: LivingFeed["sources"] = {};
  /** The picture is old: it is shown frozen. */
  stale = false;

  view: LivingRoute = {};
  L: Radial | null = null;
  M: Metro | null = null;
  /** Where each mark is drawn now, easing towards where it belongs. */
  cur = new Map<string, { x: number; y: number; a: number }>();
  labels: Label[] = [];
  labelSig = "";
  hover: string | null = null;
  chain: Set<string> | null = null;
  mhover: MetroHit | null = null;
  trans: Transition | null = null;

  /** What was running at the last state: id of the work to the id of where it runs. */
  running: Map<string, string> | null = null;
  pulses: Pulse[] = [];
  corePulse = -1e9;
  /** Changes read before this moment do not travel: they are not news. */
  quietUntil = 0;
  private seeds = new Map<string, number>();

  readonly ctx: Ctx;
  readonly still: { matches: boolean };
  constructor(ctx: Ctx, still: { matches: boolean }) {
    this.ctx = ctx;
    this.still = still;
  }

  get animated() {
    return !this.still.matches && !this.stale;
  }

  seed(s: string) {
    let v = this.seeds.get(s);
    if (v === undefined) {
      let h = 0;
      for (const c of s) h = (h * 31 + c.charCodeAt(0)) | 0;
      this.seeds.set(s, (v = Math.abs(h % 628) / 100));
    }
    return v;
  }
}
