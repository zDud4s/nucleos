/** One coherent picture from the raw answers. Pure. */
import { NOW_MARK, type RingData, type RingGroup } from "../types";
import { derive } from "./derive";
import { linkage } from "./linkage";
import { noHeadings, type Headings } from "./names";
import { network, provenance } from "./net";
import type { RawHistory, RawState } from "./raw";
import { running } from "./running";

/** Every value that is exactly `now` becomes {@link NOW_MARK}, in a fresh copy. */
function markNow<T>(x: T, now: number): T {
  if (x === now) return NOW_MARK as T;
  if (Array.isArray(x)) return x.map((v) => markNow(v, now)) as T;
  if (x !== null && typeof x === "object") {
    const out: Record<string, unknown> = {};
    for (const k in x) out[k] = markNow(x[k], now);
    return out as T;
  }
  return x;
}

export function compose(raw: RawState, history: RawHistory, now: number, heading: Headings = noHeadings): RingData {
  const link = linkage(raw.trees);
  const trees = derive(raw, history, now, link, heading);
  const net = network(trees, raw.trees, now);
  const live = running(raw, link, net.branchIds, now);
  net.nodes.push(...live.nodes);
  net.links.push(...live.links);
  provenance(net, trees, raw.trees, heading);
  const count = (g: RingGroup) => trees.filter((t) => t.group === g).length;
  return markNow(
    {
      net: {
        counts: { working: count("working"), stuck: count("stuck"), quiet: count("quiet") },
        nodes: net.nodes,
        links: net.links,
      },
      metro: { trees },
      agents: { spans: live.spans },
    },
    now,
  );
}
