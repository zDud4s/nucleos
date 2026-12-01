// §spec mapa-do-projeto

/**
 * The sides of the product, and the seam between them.
 *
 * **A side is the pair `(which folder the file sits under, which reader understands it)`**, read
 * off the paths on disk rather than a hand-written list, so the day `sidecars/` holds Rust a
 * fourth box appears without editing this file (a hand-written array rots in silence).
 *
 * **The pair is also exactly the scope the núcleo's import resolver works in**: `project_map` keys
 * Rust modules by `(top folder, stem)` precisely so `crate::` cannot cross a crate. So the sides
 * (`core · rust`, `shell · typescript`, `shell · rust`) have zero imports leaving.
 *
 * **That zero must not be read as a result.** No import crosses, and no import *could*: a Rust file
 * cannot import a TypeScript module, and the resolver refuses to look outside a file's own folder.
 * The islands say only that **these sides share no source**. What passes between them is HTTP, and
 * {@link crossing} is a tripwire for the day somebody wires them together in the file system.
 */

import type { ForeignFile, MapImport, MapModule, Reader } from "../data/project-map";
import { declaredIn } from "./map-model";

/** One side of the product: a folder, and a language something here can read. */
export interface Side {
  /** `core · rust`. The folder and the reader, joined, because `shell` alone names two boxes. */
  key: string;
  folder: string;
  reader: Reader;
  files: number;
  /** Imports with both ends inside this side. */
  imports: number;
  /**
   * Files naming at least one `§` — the only files the declared-header question applies to.
   *
   * **The same denominator {@link declaredCoverage} uses, and not this side's file count**, so the
   * boxes add up to the header above them. A module with no `§` has nothing to disambiguate;
   * counting it as undeclared would report a debt that does not exist.
   */
  citing: number;
  /** Of those, the ones carrying a `§spec` header. */
  declared: number;
  /** Files with a test beside them. The nearest thing to evidence this map has today. */
  tested: number;
}

/**
 * A folder holding files no reader here understands.
 *
 * **Not a side, and never counted as one.** `sidecars/` is Go and part of the product; `core/`'s
 * unread files are SQL migrations of a side that already has a box. Reported per folder next to
 * the sides: a folder here *and* with no side is a piece of the product this map is blind to, and
 * a folder in both is a side with something behind it.
 */
export interface Unread {
  folder: string;
  files: number;
  /** Of those, the ones that name a `§` at all. */
  citing: number;
  /** Of those, the ones that also say which document. */
  declared: number;
}

export interface Sides {
  /** Largest first, so the box order is a fact about the project and not about the alphabet. */
  sides: Side[];
  unread: Unread[];
  /** Imports whose two ends land in different sides. Zero, and see this module's header for why. */
  crossing: number;
  /**
   * The crossing imports themselves, `from → to`.
   *
   * **A count that must be zero and is not is a bug report, and one without the lines is half of
   * one.** The count stays for the sentence; these are what the sentence is about.
   */
  crossings: MapImport[];
  /**
   * Imports with an end in no side at all.
   *
   * Cannot happen while the núcleo only emits edges between modules it listed, which is why it is
   * counted: non-zero says the two halves have drifted.
   */
  loose: number;
  /** The loose imports themselves, for the same reason {@link Sides.crossings} exists. */
  strays: MapImport[];
}

/**
 * The folder a path sits in, which is as near to *which side of the product is this* as a path gets.
 *
 * A file at the repository root gets `(root)` rather than its own name, so five loose config files
 * do not become five sides.
 */
export function topFolder(path: string): string {
  const cut = path.indexOf("/");
  return cut === -1 ? "(root)" : path.slice(0, cut);
}

/** The side a readable module belongs to. */
export function sideOf(module: MapModule): string {
  return `${topFolder(module.path)} · ${module.reader}`;
}

/**
 * The sides, what each one hides, and how much passes between them.
 *
 * The seam itself is read by the núcleo and arrives on the same answer as
 * {@link ../data/project-map!Seam}; these are the sides it runs between.
 *
 * Everything is counted off the answer the structure layer already sends: no second walk and no
 * second definition of a side.
 */
export function buildSides(
  modules: MapModule[],
  imports: MapImport[],
  unread: string[],
  foreign: ForeignFile[],
): Sides {
  const sides = new Map<string, Side>();
  const of = new Map<string, string>();
  for (const module of modules) {
    const key = sideOf(module);
    of.set(module.path, key);
    const side = sides.get(key) ?? {
      key,
      folder: topFolder(module.path),
      reader: module.reader,
      files: 0,
      imports: 0,
      citing: 0,
      declared: 0,
      tested: 0,
    };
    side.files += 1;
    if (module.cites.length > 0) {
      side.citing += 1;
      // `declaredIn` and never `module.spec !== null`: a núcleo older than `Module::spec` sends no
      // field at all, `apiFetch` is a cast, and `undefined !== null` would answer *this declared*
      // about every file in the project.
      if (declaredIn(module) !== null) side.declared += 1;
    }
    if (module.tested) side.tested += 1;
    sides.set(key, side);
  }

  const crossings: MapImport[] = [];
  const strays: MapImport[] = [];
  for (const line of imports) {
    const from = of.get(line.from);
    const to = of.get(line.to);
    if (from === undefined || to === undefined) {
      strays.push(line);
      continue;
    }
    if (from === to) sides.get(from)!.imports += 1;
    else crossings.push(line);
  }

  const citing = new Map<string, ForeignFile[]>();
  for (const file of foreign) {
    const folder = topFolder(file.path);
    citing.set(folder, [...(citing.get(folder) ?? []), file]);
  }
  const unreadBy = new Map<string, number>();
  for (const path of unread) {
    const folder = topFolder(path);
    unreadBy.set(folder, (unreadBy.get(folder) ?? 0) + 1);
  }
  const quiet: Unread[] = [...unreadBy].map(([folder, files]) => {
    const named = citing.get(folder) ?? [];
    return {
      folder,
      files,
      citing: named.length,
      declared: named.filter((file) => declaredIn(file) !== null).length,
    };
  });

  const bySize = <T extends { files: number }>(a: T, b: T) => b.files - a.files;
  return {
    sides: [...sides.values()].sort(bySize),
    unread: quiet.sort(bySize),
    crossing: crossings.length,
    crossings,
    loose: strays.length,
    strays,
  };
}

/**
 * Whether a folder is a piece of the product nothing here can read.
 *
 * `sidecars/` answers yes: Go files, none of them a module, many naming a `§`. That is worth a
 * sentence of its own, because the side this map is blindest to can also be the one that has
 * finished declaring.
 */
export function isBlindSpot(sides: Sides, folder: string): boolean {
  return !sides.sides.some((side) => side.folder === folder);
}
