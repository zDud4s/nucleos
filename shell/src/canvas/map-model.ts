// §spec mapa-do-projeto
import type { ForeignFile, MapModule } from "../data/project-map";

/**
 * How much of a project has said which document its `§` numbers belong to.
 *
 * Grouping lives in `map-graphs.ts` (by dependencies, not by folder or header). This question is
 * not a layout: it is the one number saying what every confirmation elsewhere on this screen is
 * worth.
 */
export interface DeclaredCoverage {
  /** Files naming at least one section — the only files the question applies to. */
  citing: number;
  /** Of those, the ones carrying a `§spec` header. */
  saying: number;
}

/**
 * The declared-header progress of one project, counted over the files the question is about.
 *
 * **The denominator is files that cite a section, and not every file.** A module with no `§`
 * has nothing to disambiguate; counting it as undeclared would report a debt that does not exist.
 *
 * **Foreign files are counted with modules here, deliberately.** The question is *how much of this
 * project has declared*, which is about files rather than what this reader can follow, and the Go
 * sidecars hold a large share of the headers. Counting only modules would report a project as less
 * declared than it is, the one direction this number must not err in.
 */
export function declaredCoverage(
  modules: MapModule[],
  foreign: ForeignFile[],
): DeclaredCoverage {
  const citingModules = modules.filter((module) => module.cites.length > 0);
  return {
    citing: citingModules.length + foreign.length,
    saying:
      citingModules.filter((module) => declaredIn(module) !== null).length +
      foreign.filter((file) => declaredIn(file) !== null).length,
  };
}

/**
 * The document a file declares, from a payload that may not carry the field at all.
 *
 * **A núcleo older than `Module::spec` sends no `spec`, and `apiFetch<T>` is a cast**, which cannot
 * notice a missing field: `module.spec` is then `undefined` rather than `null`, and every
 * `=== null` would answer *it declared something* about a file that declared nothing (once one box
 * named `undefined` held the entire project).
 *
 * One place, so the readers cannot drift apart: `map-sides.ts` asks the same question a side at a
 * time and must get the same answer, or the top of the screen contradicts its header.
 */
export function declaredIn(file: { spec?: string | null }): string | null {
  return file.spec ?? null;
}
