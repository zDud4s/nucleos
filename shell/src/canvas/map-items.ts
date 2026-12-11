// §spec mapa-do-projeto

/**
 * One file's own declarations, laid out with the same instrument the level above it uses.
 *
 * **Nothing here is new machinery.** `layered.ts` takes names and pairs and knows nothing about
 * modules; the drawing below is {@link draw} called with different names, so there is no second
 * set of crossing counts or thresholds to keep true.
 *
 * **The instrument survives the descent because the measurement says it does.** The project is 5.9
 * dependencies a file (hence a matrix at the top), but inside a file the median is 0.90 references
 * an item and the 90th percentile 1.65, under the 2.6 that {@link reasonsNotToDraw} refuses at.
 * Files that do refuse all refuse on size, with their numbers showing.
 */

import type { FileItem, FileItems, ItemReference } from "../data/project-map";
import type { Link } from "./layered";
import { type Drawing, draw } from "./map-graphs";

/**
 * What a box is called: the bare name, unless this file gives that name to more than one thing.
 *
 * **The qualified id is the fallback and never the default.** `open` is what the reader came for
 * and `Door::open` is what the parser needed; showing it everywhere would spend box width on a
 * container that is usually the same for the whole neighbourhood. But a file with `A::new` and
 * `B::new` has two different functions called `new`, and two boxes labelled the same is the quiet
 * kind of wrong this map exists to catch, so where the short name would lie the long one is used.
 */
export function labelFor(items: FileItem[]): (id: string) => string {
  const seen = new Map<string, number>();
  for (const item of items) seen.set(item.name, (seen.get(item.name) ?? 0) + 1);
  const label = new Map<string, string>();
  for (const item of items) {
    label.set(item.id, (seen.get(item.name) ?? 0) > 1 ? item.id : item.name);
  }
  return (id) => label.get(id) ?? id;
}

/**
 * The references this file's own boxes can carry.
 *
 * An edge with an end that is not a box is dropped rather than drawn to nowhere (the same rule
 * `drawableLinks` keeps one level up), so this never counts things nobody can see.
 */
export function itemLinks(items: FileItem[], references: ItemReference[]): Link[] {
  const known = new Set(items.map((item) => item.id));
  const tally = new Map<string, Link>();
  for (const edge of references) {
    if (edge.from === edge.to || !known.has(edge.from) || !known.has(edge.to)) continue;
    const at = `${edge.from} ${edge.to}`;
    const seen = tally.get(at);
    if (seen) seen.weight += 1;
    else tally.set(at, { from: edge.from, to: edge.to, weight: 1 });
  }
  return [...tally.values()];
}

/** What this file says about itself, in the two numbers the owner's question rests on. */
export interface FileFacts {
  items: number;
  /** Reachable from outside the file. */
  exported: number;
  /** Carrying a doc comment the language itself would print. */
  documented: number;
  /** Declarations nothing else in this file uses, and that nothing outside it can reach. */
  unreachable: number;
}

/**
 * The facts a drawing cannot show, counted so they can be written beside it.
 *
 * **`unreachable` is deliberately not called *dead***: a `#[test]` helper, a trait method invoked
 * through the trait, and a React component named only by a route are all reachable in ways this
 * reader cannot see. The word says what was measured (nothing here reaches it) and leaves the
 * verdict to whoever is looking.
 */
export function fileFacts(found: FileItems): FileFacts {
  const reached = new Set(found.references.map((edge) => edge.to));
  return {
    items: found.items.length,
    exported: found.items.filter((item) => item.exported).length,
    documented: found.items.filter((item) => item.documented).length,
    unreachable: found.items.filter((item) => !item.exported && !reached.has(item.id)).length,
  };
}

/** One file's declarations, laid out and judged in the same step. */
export function buildFileItems(found: FileItems): Drawing & { links: Link[] } {
  const links = itemLinks(found.items, found.references);
  const names = found.items.map((item) => item.id);
  return { ...draw(names, links, undefined, labelFor(found.items)), links };
}
