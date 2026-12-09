// §spec mapa-do-projeto

/**
 * A layered drawing of a directed graph, and the measurement that decides whether to draw it.
 *
 * **Nothing here knows what a module is.** It takes names and pairs and returns coordinates, which
 * is why the same code lays out files inside a community and items inside a file.
 *
 * Crossings are necessary but nowhere near sufficient for readability (a zero-crossing picture was
 * four times wider than tall with 8% of edges near-vertical). Three things here answer that:
 *
 * - Layering is width-bounded rather than shortest. Longest-path layering minimises height, and
 *   minimising height is the same as maximising width.
 * - X comes from {@link assignX}, which builds vertical blocks rather than placing one row at a
 *   time. Long edges come out straight instead of bending at every layer they cross.
 * - Boxes are as wide as their label. Truncating `resolve_pending_approval` saves pixels by
 *   deleting the thing the reader came for.
 */

export const CHAR_W = 6.7;
export const PAD_X = 18;
export const MIN_W = 74;
export const NODE_H = 34;
export const GAP_X = 26;
export const GAP_Y = 84;
export const DUMMY_W = 8;

/** Above this many characters a name is split over two lines. */
export const ONE_LINE = 15;

/** One directed relationship, and how many times it was found. */
export interface Link {
  from: string;
  to: string;
  weight: number;
}

/** A drawn box: where it sits and how wide it had to be. */
export interface Placed {
  id: string;
  x: number;
  y: number;
  width: number;
  lines: string[];
}

/** One straight piece of an edge. Long edges are several, joined through invisible bends. */
export interface Segment {
  from: string;
  to: string;
  /** True when this edge had to be reversed to layer the graph — a cycle in the code. */
  reversed: boolean;
}

export interface Layout {
  nodes: Placed[];
  /** Where a long edge bends, keyed by an id no reader ever sees. */
  bends: Record<string, { x: number; y: number }>;
  segments: Segment[];
  width: number;
  height: number;
  crossings: number;
  /** Share of segments that are near vertical, 0 to 1. Readability, not decoration. */
  straight: number;
}

/**
 * A long identifier over two lines, split at the separator nearest the middle.
 *
 * Names are 14 characters at the median but 56 at the ninth decile, and wrapping takes 34% off the
 * total box width. `Type::method` splits at the colons, where a reader's eye already breaks it.
 */
export function wrap(label: string): string[] {
  const colons = label.indexOf("::");
  if (colons !== -1) return [label.slice(0, colons + 2), label.slice(colons + 2)];
  if (label.length <= ONE_LINE || !label.includes("_")) return [label];
  const parts = label.split("_");
  let cut = 1;
  let best = Number.POSITIVE_INFINITY;
  for (let i = 1; i < parts.length; i += 1) {
    const head = `${parts.slice(0, i).join("_")}_`;
    const tail = parts.slice(i).join("_");
    const cost = Math.max(head.length, tail.length);
    if (cost < best) {
      best = cost;
      cut = i;
    }
  }
  return [`${parts.slice(0, cut).join("_")}_`, parts.slice(cut).join("_")];
}

export function widthOf(label: string): number {
  const longest = Math.max(...wrap(label).map((line) => line.length));
  return Math.max(MIN_W, Math.round(longest * CHAR_W + PAD_X));
}

const key = (from: string, to: string) => `${from}\0${to}`;

/**
 * The edges that close a cycle, found by depth-first search.
 *
 * They are reversed for layering and drawn as themselves: a cycle is a fact about the code and
 * the picture has to carry it. **Which** edge of a cycle longer than two gets called the back edge
 * is decided by the order the search happened to visit — the cycle is real, that particular arrow
 * is arbitrary, and anything reporting these should say so.
 */
export function backEdges(names: string[], links: Link[]): Set<string> {
  const out = new Map<string, string[]>();
  for (const link of links) {
    if (link.from === link.to) continue;
    const list = out.get(link.from);
    if (list) list.push(link.to);
    else out.set(link.from, [link.to]);
  }
  const colour = new Map<string, number>();
  const back = new Set<string>();
  const order = [...names].sort((a, b) => (out.get(b)?.length ?? 0) - (out.get(a)?.length ?? 0));

  for (const root of order) {
    if (colour.has(root)) continue;
    colour.set(root, 1);
    const stack: Array<{ at: string; next: number }> = [{ at: root, next: 0 }];
    while (stack.length > 0) {
      const frame = stack[stack.length - 1];
      const children = out.get(frame.at) ?? [];
      if (frame.next >= children.length) {
        colour.set(frame.at, 2);
        stack.pop();
        continue;
      }
      const child = children[frame.next];
      frame.next += 1;
      const seen = colour.get(child);
      if (seen === 1) back.add(key(frame.at, child));
      else if (seen === undefined) {
        colour.set(child, 1);
        stack.push({ at: child, next: 0 });
      }
    }
  }
  return back;
}

/**
 * Longest path, then push the least urgent node out of any layer that grew too wide.
 *
 * `floor` is the only lever: raising one node's floor re-ranks everything below it for free, which
 * keeps a child under its parent without a second pass.
 */
export function rankNodes(names: string[], links: Link[], maxWidth: number): Map<string, number> {
  const into = new Map<string, string[]>();
  const outOf = new Map<string, string[]>();
  for (const link of links) {
    (into.get(link.to) ?? into.set(link.to, []).get(link.to)!).push(link.from);
    (outOf.get(link.from) ?? outOf.set(link.from, []).get(link.from)!).push(link.to);
  }
  const floor = new Map<string, number>();

  const solve = () => {
    const rank = new Map<string, number>();
    const busy = new Set<string>();
    const depth = (node: string): number => {
      const known = rank.get(node);
      if (known !== undefined) return known;
      if (busy.has(node)) return floor.get(node) ?? 0;
      busy.add(node);
      let best = floor.get(node) ?? 0;
      for (const parent of into.get(node) ?? []) best = Math.max(best, depth(parent) + 1);
      rank.set(node, best);
      return best;
    };
    for (const node of names) depth(node);
    return rank;
  };

  let rank = solve();
  for (let guard = 0; guard < names.length * 2; guard += 1) {
    const rows = new Map<number, string[]>();
    for (const [node, at] of rank) (rows.get(at) ?? rows.set(at, []).get(at)!).push(node);
    const fat = [...rows.entries()].filter(([, members]) => members.length > maxWidth);
    if (fat.length === 0) break;
    const shallowest = fat.reduce((a, b) => (a[0] <= b[0] ? a : b));
    // The node with the fewest children is the one whose descendants suffer least by waiting.
    const movable = [...shallowest[1]].sort((a, b) => {
      const byOut = (outOf.get(a)?.length ?? 0) - (outOf.get(b)?.length ?? 0);
      if (byOut !== 0) return byOut;
      const byIn = (into.get(b)?.length ?? 0) - (into.get(a)?.length ?? 0);
      return byIn !== 0 ? byIn : a.localeCompare(b);
    });
    floor.set(movable[0], shallowest[0] + 1);
    rank = solve();
  }
  return rank;
}

interface Split {
  segments: Array<{ from: string; to: string; reversed: boolean }>;
  bends: string[];
}

/**
 * Break every edge that skips a layer into one piece per layer, joined by invisible bends.
 *
 * Each piece carries whether its edge had to be turned around to layer the graph, because that is
 * the only place the fact still exists: after reversal the pair looks like any other, and a
 * two-cycle has both directions among the original links, so comparing against them cannot tell.
 */
export function withBends(
  rank: Map<string, number>,
  links: Array<Link & { reversed?: boolean }>,
): Split {
  const segments: Array<{ from: string; to: string; reversed: boolean }> = [];
  const bends: string[] = [];
  for (const link of links) {
    const reversed = link.reversed === true;
    const top = rank.get(link.from)!;
    const bottom = rank.get(link.to)!;
    if (bottom - top <= 1) {
      segments.push({ from: link.from, to: link.to, reversed });
      continue;
    }
    let previous = link.from;
    for (let at = top + 1; at < bottom; at += 1) {
      const bend = `~${link.from}>${link.to}@${at}`;
      rank.set(bend, at);
      bends.push(bend);
      segments.push({ from: previous, to: bend, reversed });
      previous = bend;
    }
    segments.push({ from: previous, to: link.to, reversed });
  }
  return { segments, bends };
}

export function countCrossings(
  rows: Map<number, string[]>,
  segments: Array<{ from: string; to: string }>,
): number {
  const at = new Map<string, [number, number]>();
  for (const [layer, members] of rows) {
    members.forEach((node, index) => at.set(node, [layer, index]));
  }
  const byGap = new Map<number, Array<[number, number]>>();
  for (const segment of segments) {
    const a = at.get(segment.from);
    const b = at.get(segment.to);
    if (!a || !b || a[0] === b[0]) continue;
    const [high, low] = a[0] < b[0] ? [a, b] : [b, a];
    (byGap.get(high[0]) ?? byGap.set(high[0], []).get(high[0])!).push([high[1], low[1]]);
  }
  let total = 0;
  for (const pairs of byGap.values()) {
    for (let i = 0; i < pairs.length; i += 1) {
      for (let j = i + 1; j < pairs.length; j += 1) {
        if ((pairs[i][0] - pairs[j][0]) * (pairs[i][1] - pairs[j][1]) < 0) total += 1;
      }
    }
  }
  return total;
}

/** Barycentre sweeps, keeping whichever pass crossed least. */
export function orderRows(
  rank: Map<string, number>,
  segments: Array<{ from: string; to: string }>,
  names: string[],
  bends: string[],
  sweeps = 16,
): { rows: Map<number, string[]>; crossings: number } {
  const rows = new Map<number, string[]>();
  for (const node of [...names, ...bends]) {
    const at = rank.get(node)!;
    (rows.get(at) ?? rows.set(at, []).get(at)!).push(node);
  }
  const into = new Map<string, string[]>();
  const outOf = new Map<string, string[]>();
  for (const segment of segments) {
    (into.get(segment.to) ?? into.set(segment.to, []).get(segment.to)!).push(segment.from);
    (outOf.get(segment.from) ?? outOf.set(segment.from, []).get(segment.from)!).push(segment.to);
  }

  const snapshot = () => new Map([...rows].map(([at, members]) => [at, [...members]]));
  let best = snapshot();
  let fewest = countCrossings(rows, segments);

  for (let sweep = 0; sweep < sweeps; sweep += 1) {
    const down = sweep % 2 === 0;
    const layers = [...rows.keys()].sort((a, b) => (down ? a - b : b - a));
    for (const layer of layers) {
      const reference = rows.get(down ? layer - 1 : layer + 1) ?? [];
      const near = new Map(reference.map((node, index) => [node, index] as const));
      const median = (node: string): number | null => {
        const neighbours = (down ? into.get(node) : outOf.get(node)) ?? [];
        const found = neighbours
          .map((other) => near.get(other))
          .filter((index): index is number => index !== undefined)
          .sort((a, b) => a - b);
        if (found.length === 0) return null;
        const middle = Math.floor(found.length / 2);
        return found.length % 2 === 1 ? found[middle] : (found[middle - 1] + found[middle]) / 2;
      };
      const members = rows.get(layer)!;
      const keyed = members.map((node, index) => ({ node, index, at: median(node) }));
      // A node with no neighbour above keeps the slot it had, so it does not drift.
      const anchored = keyed.filter((row) => row.at === null);
      const moved = keyed
        .filter((row) => row.at !== null)
        .sort((a, b) => a.at! - b.at! || a.index - b.index);
      const placed: string[] = [];
      let takenAnchored = 0;
      let takenMoved = 0;
      for (let slot = 0; slot < members.length; slot += 1) {
        if (takenAnchored < anchored.length && anchored[takenAnchored].index === slot) {
          placed.push(anchored[takenAnchored].node);
          takenAnchored += 1;
        } else if (takenMoved < moved.length) {
          placed.push(moved[takenMoved].node);
          takenMoved += 1;
        }
      }
      for (let i = takenMoved; i < moved.length; i += 1) placed.push(moved[i].node);
      for (let i = takenAnchored; i < anchored.length; i += 1) placed.push(anchored[i].node);
      rows.set(layer, placed);
    }
    const crossings = countCrossings(rows, segments);
    if (crossings < fewest) {
      fewest = crossings;
      best = snapshot();
    }
  }
  return { rows: best, crossings: fewest };
}

/**
 * Brandes–Köpf horizontal coordinate assignment.
 *
 * Placing one row at a time (median of the neighbours in *one* adjacent row) makes an edge crossing
 * five layers bend at every one of them. This builds vertical **blocks** (chains of nodes given
 * exactly the same x) and gives chains of bends priority, so a long edge becomes one straight line.
 * Four layouts are computed (aligning up and down, packing left and right) and each node keeps the
 * average of the middle two, so no single direction drags the picture.
 *
 * Follows Brandes and Köpf, *Fast and Simple Horizontal Coordinate Assignment* (2002). Node widths
 * vary here, so the minimum separation is computed per pair rather than being a constant.
 */
export function assignX(
  rows: Map<number, string[]>,
  segments: Array<{ from: string; to: string }>,
  widths: Map<string, number>,
  isBend: (id: string) => boolean,
): Map<string, number> {
  const base = [...rows.keys()].sort((a, b) => a - b).map((at) => rows.get(at)!);

  const tables = (layers: string[][]) => {
    const at = new Map<string, [number, number]>();
    layers.forEach((row, index) => row.forEach((node, slot) => at.set(node, [index, slot])));
    const above = new Map<string, string[]>();
    const push = (node: string, parent: string) => {
      const list = above.get(node);
      if (list) list.push(parent);
      else above.set(node, [parent]);
    };
    for (const segment of segments) {
      const a = at.get(segment.from);
      const b = at.get(segment.to);
      if (!a || !b) continue;
      if (b[0] === a[0] + 1) push(segment.to, segment.from);
      else if (a[0] === b[0] + 1) push(segment.from, segment.to);
    }
    for (const [node, list] of above) {
      above.set(node, [...new Set(list)].sort((x, y) => at.get(x)![1] - at.get(y)![1]));
    }
    return { at, above };
  };

  // Type 1 conflicts: an inner segment (bend to bend) crossed by one that is not. The whole point
  // is that inner segments come out vertical, so the ordinary edge is the one that gives way.
  const marked = new Set<string>();
  {
    const { at, above } = tables(base);
    for (let i = 0; i < base.length - 1; i += 1) {
      const upper = base[i];
      const lower = base[i + 1];
      let k0 = 0;
      let l = 0;
      for (let l1 = 0; l1 < lower.length; l1 += 1) {
        const node = lower[l1];
        const inner = isBend(node) ? (above.get(node) ?? []).find(isBend) : undefined;
        if (l1 === lower.length - 1 || inner !== undefined) {
          const k1 = inner === undefined ? upper.length - 1 : at.get(inner)![1];
          while (l <= l1) {
            for (const parent of above.get(lower[l]) ?? []) {
              const slot = at.get(parent)![1];
              if (slot < k0 || slot > k1) marked.add(key(parent, lower[l]));
            }
            l += 1;
          }
          k0 = k1;
        }
      }
    }
  }

  const separation = (a: string, b: string) => (widths.get(a)! + widths.get(b)!) / 2 + GAP_X;

  const one = (layers: string[][]) => {
    const { at, above } = tables(layers);
    const root = new Map<string, string>();
    const align = new Map<string, string>();
    for (const row of layers) {
      for (const node of row) {
        root.set(node, node);
        align.set(node, node);
      }
    }
    for (const row of layers) {
      let last = -1;
      for (const node of row) {
        const parents = above.get(node) ?? [];
        if (parents.length === 0) continue;
        const middles = [
          ...new Set([Math.floor((parents.length - 1) / 2), Math.floor(parents.length / 2)]),
        ];
        for (const m of middles) {
          if (align.get(node) !== node) break;
          const parent = parents[m];
          if (marked.has(key(parent, node)) || marked.has(key(node, parent))) continue;
          const slot = at.get(parent)![1];
          if (last < slot) {
            align.set(parent, node);
            root.set(node, root.get(parent)!);
            align.set(node, root.get(node)!);
            last = slot;
          }
        }
      }
    }

    // Place each block as far left as its left-hand neighbours allow, then join the classes up.
    // The paper's `place_block` recurses; this one carries its own stack, because a chain in a
    // 180-item module is deeper than a browser will recurse.
    const sink = new Map<string, string>();
    const shift = new Map<string, number>();
    const x = new Map<string, number>();
    const chain = new Map<string, string[]>();
    for (const row of layers) {
      for (const node of row) {
        sink.set(node, node);
        shift.set(node, Number.POSITIVE_INFINITY);
      }
    }
    for (const row of layers) {
      for (const node of row) {
        if (root.get(node) !== node) continue;
        const walk: string[] = [];
        let step = node;
        do {
          walk.push(step);
          step = align.get(step)!;
        } while (step !== node);
        chain.set(node, walk);
      }
    }

    for (const start of chain.keys()) {
      if (x.has(start)) continue;
      x.set(start, 0);
      const stack: Array<{ block: string; index: number }> = [{ block: start, index: 0 }];
      while (stack.length > 0) {
        const frame = stack.pop()!;
        const walk = chain.get(frame.block)!;
        let index = frame.index;
        while (index < walk.length) {
          const node = walk[index];
          const [layer, slot] = at.get(node)!;
          if (slot > 0) {
            const left = layers[layer][slot - 1];
            const leftRoot = root.get(left)!;
            if (!x.has(leftRoot)) {
              x.set(leftRoot, 0);
              stack.push({ block: frame.block, index });
              stack.push({ block: leftRoot, index: 0 });
              break;
            }
            if (sink.get(frame.block) === frame.block) sink.set(frame.block, sink.get(leftRoot)!);
            if (sink.get(frame.block) !== sink.get(leftRoot)) {
              const other = sink.get(leftRoot)!;
              shift.set(
                other,
                Math.min(
                  shift.get(other)!,
                  x.get(frame.block)! - x.get(leftRoot)! - separation(left, node),
                ),
              );
            } else {
              x.set(
                frame.block,
                Math.max(x.get(frame.block)!, x.get(leftRoot)! + separation(left, node)),
              );
            }
          }
          index += 1;
        }
      }
    }

    const placed = new Map<string, number>();
    for (const row of layers) {
      for (const node of row) {
        const blockRoot = root.get(node)!;
        const drift = shift.get(sink.get(blockRoot)!)!;
        placed.set(node, x.get(blockRoot)! + (Number.isFinite(drift) ? drift : 0));
      }
    }
    return placed;
  };

  const runs: Array<Map<string, number>> = [];
  for (const flipVertical of [false, true]) {
    for (const flipHorizontal of [false, true]) {
      let layers = flipVertical ? [...base].reverse() : base.map((row) => [...row]);
      if (flipHorizontal) layers = layers.map((row) => [...row].reverse());
      const placed = one(layers);
      if (flipHorizontal) for (const [node, at] of placed) placed.set(node, -at);
      runs.push(placed);
    }
  }

  const span = (placed: Map<string, number>) => {
    let low = Number.POSITIVE_INFINITY;
    let high = Number.NEGATIVE_INFINITY;
    for (const [node, at] of placed) {
      low = Math.min(low, at - widths.get(node)! / 2);
      high = Math.max(high, at + widths.get(node)! / 2);
    }
    return [low, high] as const;
  };
  const spans = runs.map(span);
  let narrow = 0;
  for (let i = 1; i < spans.length; i += 1) {
    if (spans[i][1] - spans[i][0] < spans[narrow][1] - spans[narrow][0]) narrow = i;
  }
  // Left-packed layouts line up on the left edge, right-packed ones on the right.
  runs.forEach((placed, index) => {
    const offset =
      index % 2 === 0 ? spans[narrow][0] - spans[index][0] : spans[narrow][1] - spans[index][1];
    for (const [node, at] of placed) placed.set(node, at + offset);
  });

  const out = new Map<string, number>();
  for (const node of runs[0].keys()) {
    const values = runs.map((placed) => placed.get(node)!).sort((a, b) => a - b);
    out.set(node, (values[1] + values[2]) / 2);
  }

  // Each of the four layouts keeps its boxes apart, but the average of four does not have to: a box
  // can take its middle two values from runs 1 and 2 while its neighbour takes them from 3 and 4.
  // One pass per row pushes only the box that overlaps.
  for (const row of base) {
    for (let i = 1; i < row.length; i += 1) {
      const left = row[i - 1];
      const node = row[i];
      const need = out.get(left)! + separation(left, node);
      if (out.get(node)! < need) out.set(node, need);
    }
  }
  return out;
}

/**
 * The whole drawing, from names and links.
 *
 * Reversed edges are drawn as themselves, marked, and left for whoever renders to decide how loud
 * to be about them.
 */
export function layout(
  names: string[],
  links: Link[],
  maxWidth = 6,
  labelOf: (id: string) => string = (id) => id,
): Layout {
  // Sorted before anything reads them, so the same graph always draws the same way (the
  // depth-first search below would otherwise visit children in a different order per call).
  links = [...links].sort((a, b) => a.from.localeCompare(b.from) || a.to.localeCompare(b.to));
  const back = backEdges(names, links);
  const seen = new Set<string>();
  const forward: Array<Link & { reversed: boolean }> = [];
  for (const link of links) {
    if (link.from === link.to) continue;
    const turned = back.has(key(link.from, link.to));
    const from = turned ? link.to : link.from;
    const to = turned ? link.from : link.to;
    // Either orientation being a back edge makes this pair part of a cycle. A two-cycle
    // collapses to the link that was *not* turned around, so asking only about the surviving
    // direction would report no cycle.
    const reversed = turned || back.has(key(link.to, link.from));
    if (from === to || seen.has(key(from, to))) continue;
    seen.add(key(from, to));
    forward.push({ from, to, weight: link.weight, reversed });
  }

  const rank = rankNodes(names, forward, maxWidth);
  const { segments: pieces, bends } = withBends(rank, forward);
  const { rows, crossings } = orderRows(rank, pieces, names, bends);

  // Sized by what the box says, not by its id: two files in different folders can share a name,
  // so the identity is the path, which is not what fits in a box.
  const widths = new Map<string, number>();
  for (const name of names) widths.set(name, widthOf(labelOf(name)));
  for (const bend of bends) widths.set(bend, DUMMY_W);
  const bendSet = new Set(bends);
  const x = assignX(rows, pieces, widths, (id) => bendSet.has(id));

  let left = Number.POSITIVE_INFINITY;
  let right = Number.NEGATIVE_INFINITY;
  for (const [node, at] of x) {
    left = Math.min(left, at - widths.get(node)! / 2);
    right = Math.max(right, at + widths.get(node)! / 2);
  }
  const nudge = Number.isFinite(left) ? -left : 0;

  const nodes: Placed[] = names
    .filter((name) => x.has(name))
    .map((name) => ({
      id: name,
      x: Math.round(x.get(name)! + nudge),
      y: rank.get(name)! * GAP_Y,
      width: widths.get(name)!,
      lines: wrap(labelOf(name)),
    }));
  const bendsOut: Record<string, { x: number; y: number }> = {};
  for (const bend of bends) {
    bendsOut[bend] = { x: Math.round(x.get(bend)! + nudge), y: rank.get(bend)! * GAP_Y };
  }

  const segments: Segment[] = pieces;

  const near = segments.filter((segment) => {
    const a = x.get(segment.from);
    const b = x.get(segment.to);
    return a !== undefined && b !== undefined && Math.abs(a - b) < 60;
  }).length;

  return {
    nodes,
    bends: bendsOut,
    segments,
    width: Number.isFinite(right) ? Math.round(right + nudge) : 0,
    height: (Math.max(...rank.values(), 0) + 1) * GAP_Y,
    crossings,
    straight: segments.length === 0 ? 1 : near / segments.length,
  };
}
