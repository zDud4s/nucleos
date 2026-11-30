// §spec mapa-do-projeto
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch } from "./client";
import { keys } from "./keys";

/**
 * A project's structure layer, and the join the núcleo now computes over it.
 *
 * The structure — what modules exist and what they import, derived off disk and always true — plus
 * the {@link Junction}, which reads the approved decisions against that structure and says, one
 * decision at a time, what does *not* match. The value is in the junction.
 */

export type Reader = "rust" | "typescript";

/**
 * One `§` reference found in a source file.
 *
 * **`named` is a candidate for a document slug and never a document.** Nothing lexical tells a slug
 * from an English word: `§4.4 rule` yields `"rule"` exactly the way `§6.4 workspace-de-projeto`
 * yields the slug. The núcleo checks candidates against the real spec slugs when it joins, but
 * what arrives here, hanging off a module or a foreign file, is the raw candidate. Do not read a
 * non-null `named` as *this citation points at that document*.
 */
export interface Citation {
  /** The section label, normalized: `7`, `6.4`, `5.3a`. Never the `§`, never the punctuation after. */
  section: string;
  named: string | null;
}

export interface MapModule {
  path: string;
  reader: Reader;
  /**
   * The file's own gesture at a spec section — its source contains a `§`.
   *
   * **Not the same question as {@link MapModule.cites} being empty, and the two disagree on
   * purpose.** A file holding a bare `§` with no number is `declares: true, cites: []`; a module
   * citing nothing itself whose sibling test names `§9.2` is `declares: false, cites: [{9.2}]`.
   * §5.1's *code nobody asked for* is that second question and not this one — it is counted by
   * {@link Counts.unclaimed}, which is the number a surface should show.
   */
  declares: boolean;
  /**
   * The sections this module names, **including the ones only its sibling test names**.
   *
   * A Rust module keeps its tests in the same file, so folding in the `*.test.tsx` sibling keeps
   * one declaration answering the same way in both languages.
   *
   * **Not deduplicated by section, so `cites.length` is not a section count.** The núcleo dedups
   * by the whole citation: `§9.2 risk` and `§9.2 spike` in one file yield two rows, so as not to
   * throw a trailing candidate away. Group by `.section` before counting or displaying.
   */
  cites: Citation[];
  /**
   * The document this file declares with a `§spec` header, or `null`.
   *
   * **This is what decides whether a confirmation means anything.** A bare `§7` names a section
   * of *some* document; the header says which. A surface reporting how firmly decisions are tied
   * to code has to say how much of the project has declared.
   *
   * **Read from this file's own source and never from its sibling test**, unlike {@link
   * MapModule.cites}, which folds the two: a declaration is a claim about *this file*.
   */
  spec: string | null;
  tested: boolean;
}

export interface MapImport {
  from: string;
  to: string;
}

/**
 * A file that names a section in a language no reader here understands — the Go sidecars, mostly.
 *
 * **Not a {@link MapModule}, and never counted with one.** Nothing here knows what a Go file
 * imports or whether anything tests it, so calling one a module would let it borrow an unearned
 * confidence. It is carried anyway because without it the junction's *declared, with no code*
 * would be a lie: a decision a Go sidecar implements would come back claimed by nothing.
 *
 * **This is the top-level `foreign`, and it is not {@link Anchored.foreign}**, which is a
 * `string[]` of paths hanging off a single decision.
 */
export interface ForeignFile {
  path: string;
  cites: Citation[];
  /**
   * The document this file declares, exactly as {@link MapModule.spec} carries it.
   *
   * Foreign files declare too: the header is found by a substring search that needs no
   * per-language parser. Leaving it off would make the sidecars read as undeclared.
   */
  spec: string | null;
}

/**
 * How firmly one approved decision is tied to code.
 *
 * **Four values, and no two of them may be merged.** Collapsing any pair would make a surface
 * claim something nobody measured — the false confidence this feature exists to cure.
 *
 * - **`"declared"`** — a **readable** module names this section *and* names a document this
 *   project has (`§6.4 workspace-de-projeto`). Certain, and the only value that may be drawn as a
 *   confirmation. Few or none exist while citations do not say which document their `§` belongs
 *   to; that is unattributed citations, not a defect in the join.
 * - **`"ambiguous"`** — something names the section and this map cannot confirm it meant *this*
 *   decision. **Two different uncertainties share the value:** *which document is this?* (a bare
 *   `§7` may be any spec's §7) and *this is code I cannot read* (a Go sidecar). **The anchor does
 *   not tell them apart; {@link Anchored.modules} and {@link Anchored.foreign} do.** A surface
 *   drawing this value without looking at those two lists shows the weaker claim for both. There
 *   is no fifth value because the two are not disjoint: an unslugged citation inside a Go file is
 *   both at once.
 * - **`"silent"`** — **nothing anywhere** names this section: no module, no foreign file, nothing
 *   in any language scanned. This is *declared, with no code*. **It is the one value here that is
 *   sound despite the ambiguity above** — nothing claims it under *any* document.
 * - **`"unnumbered"`** — the heading the decision was copied from carries no number, so nothing
 *   could be looked for. **Not a claim about the code.** Do not fold it into `"silent"`: *nothing
 *   claims this* is the report of a search, and here no search ran.
 */
export type Anchor = "declared" | "ambiguous" | "silent" | "unnumbered";

/** One approved decision, with everything the structure layer can say about it and nothing more. */
export interface Anchored {
  decision_id: number;
  /**
   * The line's number within its spec's extraction, carried through untouched.
   *
   * The owner approved that spec as a numbered list, so a client can reproduce that order.
   */
  ordinal: number;
  spec_slug: string;
  /**
   * The heading as the model copied it — `## 4.1 Três tipos de decisão` — and not the number read
   * off it. The owner approved this string, so this is the string that goes back to them; the
   * number is an internal step and shows up only as {@link Anchored.anchor}.
   */
  section: string;
  text: string;
  /** The same two words {@link MapDecision.kind} carries, for the reason given on {@link DecisionKind}. */
  kind: DecisionKind;
  anchor: Anchor;
  /**
   * Readable modules naming this section, sorted by path. Empty for `"silent"` and
   * `"unnumbered"` — in the first case because nothing was found, in the second because nothing
   * was sought, and those are not the same emptiness.
   */
  modules: string[];
  /**
   * Paths naming it in a language this map cannot read.
   *
   * **A `string[]` of paths, and not the top-level {@link ForeignFile}[]** — the two `foreign`
   * keys on this payload sit at different levels and carry different shapes.
   *
   * **Separate from {@link Anchored.modules} and never merged into it**: *we know something is
   * there* and *we can see what it is* are different facts. It also keeps `"silent"` honest.
   */
  foreign: string[];
  /**
   * What somebody wrote down as this decision's files, or `null` when nobody has.
   *
   * **The only anchor on this map with a memory.** {@link Anchored.modules} is recomputed from
   * the working tree on every read, so deleting the `§7.1` from a file drops the decision into
   * *declared, with no code* looking like one nobody ever implemented. A record survives that.
   *
   * **`null` and an empty `paths` are different facts.** `null` is *nobody has written anything
   * down*; an empty list is *somebody wrote down that none are* — a deliberate withdrawal.
   */
  record: AnchorRecord | null;
}

/**
 * The numbers behind §5.3's header.
 *
 * They reconcile, and the núcleo asserts it rather than promising it:
 * `declared + ambiguous + silent + unnumbered === decisions`, and every module counted is in
 * exactly one of `unclaimed`, `unmatched`, or some {@link Anchored.modules}.
 *
 * **Not a percentage, and never one**: dividing any pair of these would manufacture the single
 * collapsed number the map refuses.
 */
export interface Counts {
  decisions: number;
  declared: number;
  ambiguous: number;
  silent: number;
  unnumbered: number;
  unclaimed: number;
  unmatched: number;
}

/**
 * The intention layer read against the structure layer: what does not match.
 *
 * `decisions` holds *declared, with no code* under the `"silent"` anchor; `unclaimed` is *code
 * nobody asked for*; `unmatched` is neither, and is nearly every module while approval has barely
 * started. Folding `unmatched` into `unclaimed` would inflate the one number meant to be put in
 * front of somebody.
 *
 * *À espera* and *silenciado* are not derived here: both mean the triager looked, which is
 * {@link ProjectMap.triage}'s business.
 */
export interface Junction {
  /** Ordered by `spec_slug`, then `ordinal`, then id — deterministic rather than final. */
  decisions: Anchored[];
  /** Modules naming no section at all. §5.1's *code nobody asked for*. */
  unclaimed: string[];
  /** Modules naming a section no approved decision names. Neither orphan nor matched. */
  unmatched: string[];
  counts: Counts;
}

/**
 * The owner's three answers, and the only three.
 *
 * **`snake_case` on the wire because `map_stamp::Verdict` derives it, and the daemon parses this
 * field with the derived `Deserialize`**: a fourth word is refused before the handler runs, so a
 * typo here is a `422` and never a verdict nobody gave.
 */
export type Verdict = "settled" | "partial" | "withdrawn";

/**
 * What a settled stamp is standing on: whether it will ever come back to ask, and — when it will
 * not — which of the reasons it will not.
 *
 * **Five, and none may be merged.** Four of the five are a green worth less than it looks, each
 * with a different cure: `guessed` by putting a document slug on a citation, `no_anchor` by
 * writing a citation at all, `untracked` by a `.gitignore` line **or** by a `git add` — nothing
 * can tell which — and `no_repository` by nothing, because it is not a defect.
 */
export type Watch = "watched" | "guessed" | "no_anchor" | "untracked" | "no_repository";

/**
 * Why a stamp stopped being true, tagged on `kind`.
 *
 * A lapsed node shows the diff between what was stamped and what is there now, so the owner can
 * judge whether it is cosmetic. Hence three lists inside `moved`: a changed blob asks *is this
 * still what you wanted?*, a new path *did you ever look at this?*, a gone path *was that
 * deliberate?*.
 *
 * **`unreadable` is not a `moved` with empty lists and must never be drawn as one.** It says the
 * comparison could not be made at all; reading it as *everything vanished* would report a change
 * that nothing measured, which is the silently-wrong answer this map exists to stop.
 */
export type Lapse =
  | { kind: "moved"; changed: string[]; added: string[]; gone: string[] }
  | { kind: "stale"; note: string }
  | { kind: "unreadable" };

/**
 * What became of one decision's verdict, read at one instant — tagged on `state`.
 *
 * **Five, exhaustive and mutually exclusive**, so {@link StampCounts} reconciles against them the
 * way {@link Counts} reconciles against the anchors.
 *
 * **This is the verdict axis with expiry applied, not the triager's derived state.** Nothing here
 * borrows the triager's vocabulary: `lapsed` is what became of something *the owner* said, while
 * *à espera* is what the **triager** thinks is worth the owner's attention; mixing them would read
 * on screen as the model having decided this.
 */
export type Standing =
  | { state: "never" }
  | { state: "settled"; stamped_at: string; watch: Watch }
  | { state: "partial"; stamped_at: string; note: string }
  | { state: "lapsed"; stamped_at: string; why: Lapse }
  | { state: "withdrawn"; stamped_at: string; note: string | null };

/**
 * The panel's header counts.
 *
 * `settled + partial + never + lapsed + withdrawn === decisions`, and the núcleo asserts it — a
 * header is where a reader stops checking, so a total that does not reconcile is false confidence.
 *
 * **Not a percentage, and never one**: dividing any pair of these would manufacture the single
 * collapsed number the map refuses.
 *
 * `unwatched` is `no_anchor + untracked + no_repository`, derived in the núcleo on purpose: `core/`
 * is the single owner of this map's derivations, and a shell adding the three itself would drift
 * the day a fourth silence is added. `guessed` is deliberately **not** part of it — a guessed
 * anchor does expire; what is uncertain is whether it expires against the right files.
 */
export interface StampCounts {
  /** §5.3's `N carimbadas`. */
  settled: number;
  /** §5.3's `M a meio`. */
  partial: number;
  /** §5.3's `K nunca vistas`. Debt, and it is supposed to be uncomfortable (§5.3, §10). */
  never: number;
  /** §5.3's `J à tua espera` — today. Slice 5's triager adds to it out of `never`, not out of here. */
  lapsed: number;
  /** Not in the header. §5.2 wants a withdrawal out of the way, not out of sight. */
  withdrawn: number;
  /** How many of `settled` expire against an anchor set matched by section number alone. */
  guessed: number;
  /** How many of `settled` are green over a section no readable module names. */
  no_anchor: number;
  /** How many of `settled` name modules git reports none of. */
  untracked: number;
  /** How many of `settled` are in a project with no git repository (§11). */
  no_repository: number;
  /** The greens that will never come back to ask: `no_anchor + untracked + no_repository`. */
  unwatched: number;
  /** Every approved decision, so the five standings above can be seen to reconcile. */
  decisions: number;
}

/**
 * The triager's answer about one decision, and there are two of them.
 *
 * **The missing third is the whole design.** There is no `"approved"`, no `"ok"`, no `"settled"`:
 * turning something green is the owner's act alone, and a third word here would hand that
 * authority to the model. `0119`'s `CHECK (verdict IN ('flagged','silenced'))` is the copy of that
 * rule a caller cannot go round, and this type must not be wider than it.
 *
 * **Neither value is a statement about the code.** `"silenced"` does not say the decision is
 * fine; it says the triager saw nothing worth the owner's time — *"o triador não viu nada
 * estranho. Ninguém olhou. Não é verde."* It must never share a colour with a stamp.
 */
export type Judgement = "flagged" | "silenced";

/** One triage judgement as the table holds it. Field for field off `map_store::Judged`. */
export interface Judged {
  decision_id: number;
  judgement: Judgement;
  /** Why, in the triager's own words. Never empty — the table refuses it. */
  reason: string;
  /** Which brain answered: a pile that will not say who filled it cannot be repaired. */
  model: string;
  computed_at: string;
  /**
   * What the triager looked at, hashed.
   *
   * On the row and never compared here: the comparison needs the digest of the inputs **as they
   * are now**, which means reading the repository. The núcleo does it and hands over what survived,
   * marked by {@link Held.checked}.
   */
  inputs_digest: string;
  /**
   * This sentence was written by the daemon rather than by a model.
   *
   * **{@link Judged.model} names the brain that ANSWERED, and that stays true of an answer nobody
   * could read.** `map_triage::unreadable_flag` records such a failure as a flag rather than
   * dropping it, so the sentence in `reason` is sometimes the daemon's note about a model and not
   * a model's note about the code. Drawn under `model` alone, it reads as the model's opinion.
   *
   * **Computed by the núcleo, in the one place a row of that table becomes a value.** Do not
   * re-spell `map_triage::DAEMON_MARK` in TypeScript: a convention spelled in two languages drifts.
   */
  machine_written: boolean;
}

/**
 * A judgement the map is still holding, and whether this reading could re-check it.
 *
 * **Three-valued staleness wearing two fields.** A judgement whose inputs have moved is not an
 * answer about the code as it stands and never arrives at all. One whose digest could not be
 * *computed* — git would not say what the anchors are — is neither current nor expired, and it
 * arrives with `checked: false`.
 *
 * **A surface may not draw such a row as verified, and may not drop it either.** Dropping it would
 * be wrong at the scale of a whole project: one git hiccup makes every stored judgement stale at
 * once, and the map would report a huge backlog as *nunca vista*. A flag we could not re-verify is
 * still a flag.
 */
export interface Held extends Judged {
  checked: boolean;
}

/**
 * The `K` and `J` header numbers, tallied over exactly the judgements the map is holding.
 *
 * `flagged + silenced + untriaged === stamps.never`, and `unseen === silenced + untriaged`, and
 * `waiting === stamps.lapsed + flagged`. The núcleo builds all of it in one pass and asserts it.
 *
 * **A silence stays inside `unseen`.** *Silenciado* is *"o triador não viu nada estranho.
 * **Ninguém olhou.** Não é verde"*, so a silenced decision is still debt nobody has given a
 * verdict on. Subtracting it would let a triager that silences three hundred decisions drive the
 * debt figure to **zero** over a backlog nobody has read. What a silence buys is exactly one
 * thing: **not being in `waiting`.**
 *
 * **Not a percentage, and never one.**
 */
export interface TriageCounts {
  /** In `never`, and the triager asked for the owner's eyes. The only pile that leaves `unseen`. */
  flagged: number;
  /** In `never`, and the triager saw nothing worth the owner's time. **Still inside `unseen`.** */
  silenced: number;
  /** In `never`, and no current judgement describes it: never triaged, or the answer has gone stale. */
  untriaged: number;
  /** §5.3's `K nunca vistas` — `silenced + untriaged`. Derived by the núcleo, never re-derived here. */
  unseen: number;
  /** §5.3's `J à tua espera` — `stamps.lapsed + flagged`. */
  waiting: number;
  /** How many of `flagged + silenced` this reading could **not** re-check. A subset, never a fourth bucket. */
  unchecked: number;
}

/**
 * How long ago the most recent of a decision's anchor files moved — tagged on `state`.
 *
 * **Five values, and the four without a timestamp are four different silences.** They sort in the
 * same region and mean entirely different things; rendering them identically is false confidence.
 *
 * - `"moved"` — inside the window, at that committer date in **Unix seconds** (not milliseconds,
 *   and not a string).
 * - `"older"` — anchored, and nothing moved inside the window. Says nothing about how much older:
 *   two hundred and one commits ago and a thousand are both this, which is the approximation
 *   {@link Recency.window} exists to announce.
 * - `"unanchored"` — nothing to move. A fact about the decision and not about git.
 * - `"foreign_only"` — **nothing this map can read names it, and something it cannot read does.**
 *   It must never be drawn as *nothing implements this*: that is the failure {@link Anchored.foreign}
 *   was added to prevent, on a new axis.
 * - `"unknown"` — anchored, and git would not say. Never written when there is a window.
 */
export type Age =
  | { state: "moved"; at: number }
  | { state: "older" }
  | { state: "unanchored" }
  | { state: "foreign_only" }
  | { state: "unknown" };

/**
 * The ordering by recency of anchor code, and how far it can see.
 *
 * **Beside `junction.decisions` rather than inside it, because the order is only half the answer.**
 * A panel drawing the list without the window's size would present a mostly arbitrary tail with
 * the same confidence as the head.
 *
 * **The head is not as ordered as it looks.** While citations do not say which document their `§`
 * belongs to, a decision's anchor set is every module citing that section *number*, so many
 * decisions share the same most recent timestamp. A tie has to render as a tie.
 */
export interface Recency {
  /**
   * How many commits the walk asked for, or `null` when git would not say — the number a panel puts
   * in *"ordered by what moved in the last N commits"*, and the sentence it must not write when
   * this is absent.
   */
  window: number | null;
  /** Where each decision fell in that window, **keyed by `decision_id` as a string**. */
  ages: Record<string, Age>;
}

/**
 * One row of the silenced pile: a silencing, with the decision it was about.
 *
 * **The decision's own words travel with it**, or reading this means cross-referencing hundreds of
 * ids.
 *
 * **Filtered by neither standing, staleness nor retirement**, the opposite of what `GET /map` does
 * with the same table, deliberately. That route answers *what is true now*; this one answers *what
 * the triager did*, and each filter would delete evidence: a stamp shows a silence was premature,
 * a silence about code that has since moved should be reread, and a retirement is reported as
 * {@link Silencing.retired} rather than by the row vanishing.
 */
export interface Silencing {
  decision_id: number;
  spec_slug: string;
  section: string;
  text: string;
  reason: string;
  model: string;
  computed_at: string;
  /** The decision has since been retired. On the row, because hiding it deletes a bug report by its own subject. */
  retired: boolean;
}

/**
 * The silenced pile as one read of it: the newest rows, and how many there are altogether.
 *
 * **`total` is the count before the cap and never `rows.length`.** The table is append-only and
 * the read is capped; a capped list reads as the whole pile. Print the remainder.
 */
export interface SilencedPile {
  rows: Silencing[];
  total: number;
}

/**
 * What one triage run did, and — the half that is easy to leave out — what it did **not**.
 *
 * **Counts and never a bare success.** *"Ran and nothing happened"* and *"ran and everything was
 * already current"* are different facts. `in_scope` is the total and everything else is a bucket
 * of it.
 */
export interface TriageReport {
  /** Decisions in `never`, which is the whole of what the triager is allowed to look at. */
  in_scope: number;
  /** Judged already, against inputs that have not moved since. Cost nothing and asked nothing. */
  already_current: number;
  /** Answered and written this run. The only field that grew the table. */
  judged: number;
  /**
   * The model answered, the answer was not a judgement, and a **flagged** row was written saying
   * so — rows written this way, never rows withheld.
   *
   * Apart from {@link TriageReport.unanswered} because the two send whoever is debugging to
   * different places: this one to the prompt, that one to the machine.
   */
  unreadable: number;
  /** Nobody answered: the run itself failed. A machine that is down, not a question that is wrong. */
  unanswered: number;
  /** The decision stopped being one this map holds between the reading and the write. Expected to be zero. */
  vanished: number;
  /**
   * Stale, and the cap stopped the run before reaching them. **The field the report exists for.**
   *
   * The batch is capped. A run that truncated and said nothing reads as *covered everything*.
   */
  left_over: number;
  /** In scope, and skipped because git would not say what their anchor code is. Skipped, never triaged under a failed digest. */
  unreadable_anchors: number;
}

/** A call site this scan could say nothing about, because its path is not a literal. */
export interface SeamSite {
  file: string;
  line: number;
}

/** One call from the shell to the daemon, with its path as written. */
export interface SeamCall {
  /** The path with every interpolated expression written `{}`, and the query string dropped. */
  path: string;
  file: string;
  line: number;
}

/**
 * A call whose path is partly assembled at run time.
 *
 * **Neither a match nor a miss, and drawn as neither.** A path like `/email/queue` with a trailing
 * expression is one the núcleo's scan cannot finish reading: what the expression appends may be a
 * query string, another segment or nothing. Counting it as matched would claim a route was reached
 * that may not be; counting it as missing would report a bug in working code.
 */
export interface SeamComputed extends SeamCall {
  /** Routes this call could be. Empty when none fits under any reading. */
  candidates: string[];
}

/**
 * The boundary between the two sides of the product, read from both ends.
 *
 * Nothing in `core/` imports anything in `shell/`, so the two sides drawn as boxes look
 * independent and are not. The boundary is this list of routes: what the núcleo registers, and
 * what the shell asks for.
 */
export interface Seam {
  /** Every route the daemon registers outside its own tests. **This is the boundary.** */
  served: string[];
  /** Call sites found, including the ones whose path could not be read. */
  calls: number;
  matched: number;
  computed: SeamComputed[];
  /**
   * Calls matching no served route under any reading.
   *
   * **The finding.** A screen asking for a route nobody serves compiles, ships, and fails in front
   * of whoever opened it.
   */
  unmatched: SeamCall[];
  /**
   * Call sites handing in a path built elsewhere.
   *
   * Not noise to hide: a route only these reach appears in {@link Seam.uncalled} as though nothing
   * wanted it, so this number is what says how much that list is worth.
   */
  opaque: SeamSite[];
  /**
   * Served routes no call here reaches — **and *no screen* is not *nothing*.**
   *
   * The hooks, the webhook and the browser's verbs are called by agents and sidecars over the same
   * HTTP, which this scan does not read. Read as dead code, this list deletes working routes.
   */
  uncalled: string[];
}

/** An import whose importer sits in a lower layer than the module it imports. */
export interface LayerViolation {
  from: string;
  to: string;
  from_layer: number;
  to_layer: number;
  /** True when the edge is absent from the frozen baseline imports. */
  new: boolean;
}

/** Layer per module path, the paths the owner moved by hand, and the upward imports. */
export interface Layering {
  modules: Record<string, number>;
  overridden: string[];
  violations: LayerViolation[];
}

export interface ProjectMap {
  modules: MapModule[];
  imports: MapImport[];
  /**
   * The seam, on this answer rather than behind a route of its own: it is on screen the moment the
   * map is, and a second request would walk the tree again. `map/items` is the opposite case and
   * has its own route: it is asked about one file, once somebody opens it.
   *
   * **Optional because `apiFetch<T>` is a cast:** a daemon older than this field sends no `seam`
   * and TypeScript would still hand the object over as though there were one (`seam.served.length`
   * then throws and takes the map screen down). The panel says *this daemon does not report the
   * boundary* rather than showing a boundary of zero routes, which is false.
   */
  seam?: Seam;
  /**
   * The layering of the modules and the imports that break it. Optional for `seam`'s reason: an
   * older daemon sends no `layers`, and the view says so rather than drawing an empty stack.
   */
  layers?: Layering;
  /**
   * Files no reader here understands, kept rather than dropped.
   *
   * Mostly real code — the Go sidecars, the SQL migrations, the stylesheets and the scripts —
   * and keeping them is the whole point: a map that showed only what it could read would
   * quietly claim `sidecars/` does not exist. A tail of it was never source at all, being
   * assets and configuration. It measures what this map cannot see, and nothing that is wrong.
   */
  unread: string[];
  /** The subset of {@link ProjectMap.unread} that names a `§` at all, with the sections it names. */
  foreign: ForeignFile[];
  junction: Junction;
  /**
   * Where each decision stands, **keyed by `decision_id` as a string**.
   *
   * `Record<string, Standing>` and not `Record<number, …>`, because the núcleo sends a
   * `BTreeMap<i64, _>` and JSON object keys are strings. Typed with `number` this compiles, and
   * then `standings[row.decision_id]` reads `undefined` at runtime for every row. Join with
   * `String(id)`.
   *
   * A map and never a parallel array: `map_join::join`'s order is deterministic rather than final,
   * and index-aligned arrays would survive a re-sort by drawing one decision's verdict against
   * another's text.
   */
  standings: Record<string, Standing>;
  /** The header counts, tallied by the núcleo from exactly the standings above. */
  stamps: StampCounts;
  /**
   * What the triager said about each decision, **keyed by `decision_id` as a string** — and only
   * where that is still an answer about this map.
   *
   * Two filters stand between the table and this field, and both are required for the numbers to
   * add up: a judgement about a since-stamped decision describes one that has left triage's scope,
   * and a judgement whose inputs have moved describes code that has since changed.
   *
   * `Record<string, Held>` for {@link ProjectMap.standings}' reason — the núcleo sends a
   * `BTreeMap<i64, _>` and JSON object keys are strings. Join with `String(id)`.
   */
  triage: Record<string, Held>;
  /** The `J` and `K` header numbers, tallied in the same pass that built `triage`. */
  triage_counts: TriageCounts;
  /**
   * **One fact about this whole reading, and never a fact about any single decision.**
   *
   * The route computes one digest for the union of every decision's anchors — the alternative is
   * up to 350 process spawns per open — so a git that will not answer takes every settled stamp in
   * the project to `Lapse.unreadable` at the same instant. This flag buys one sentence instead of
   * hundreds of identical rows.
   *
   * **`false` for a project with no git repository at all**, which is not a fault: there is
   * nothing to retry, and the copy under this flag says *try again*. Such a project gets `Watch`
   * `"no_repository"` on its greens instead, a permanent fact.
   */
  git_would_not_answer: boolean;
  /**
   * What `junction.decisions` is sorted by, and how far that sort can see.
   *
   * The list arrives already in this order; drawing it without {@link Recency.window} would
   * present a tail nothing measured with the same confidence as the head.
   */
  recency: Recency;
  /**
   * When this project's triager last answered anything, or `null` if it never has.
   *
   * **The one thing {@link ProjectMap.triage} and {@link ProjectMap.triage_counts} cannot say.**
   * Both describe what is true now, so a run that flagged everything and whose answers have since
   * gone stale empties both — indistinguishable, from those two alone, from a project nobody has
   * ever pressed the button on. Those are different facts, and only one of them is *nobody has
   * looked at this with a model yet*.
   *
   * **Unfiltered by staleness and by standing**, so `null` means *no run has ever happened here*
   * and never *nothing it said still stands*. The second sentence is one the counts already carry.
   */
  last_triaged_at: string | null;
}

/**
 * Read when the mode opens, and not polled.
 *
 * Polling would walk the whole tree off disk on every tick.
 */
export function useProjectMap(projectId: string | null) {
  return useQuery({
    queryKey: keys.projects.map(projectId ?? ""),
    queryFn: () => apiFetch<ProjectMap>(`/projects/${encodeURIComponent(projectId ?? "")}/map`),
    enabled: projectId !== null && projectId !== "",
  });
}

/**
 * What kind of thing one declaration is, at the resolution a drawing cares about.
 *
 * Coarser than either language's grammar on purpose, and the núcleo's `map_items::ItemKind` argues
 * why: `struct`, `enum`, `type` and `interface` are one shape on a screen, and four legends nobody
 * reads is worse than one word that is true.
 */
export type ItemKind = "function" | "method" | "shape" | "constant" | "module" | "contract";

/** One thing a file declares. */
export interface FileItem {
  /** Unique within the file: the bare name, or `Type::method` where it has a container. */
  id: string;
  /** What a box is labelled with. */
  name: string;
  container: string | null;
  kind: ItemKind;
  /** Anything outside this file can reach it — `pub` in any form, or `export`. */
  exported: boolean;
  documented: boolean;
  /** 1-based, and the declaration's own line rather than its doc comment's. */
  line: number;
}

/** One declaration names another, inside the file that declares both. */
export interface ItemReference {
  from: string;
  to: string;
}

/** One field of a struct, or one variant of an enum (Rust only). */
export interface ItemMember {
  /** The id of the {@link FileItem} this belongs to. */
  owner: string;
  /** The field's name (`0`, `1`… for a tuple struct) or the variant's. */
  name: string;
  kind: "field" | "variant";
  /** A field's type, or a variant's payload as written; `null` for a unit variant. */
  ty: string | null;
  /** A field written `pub` in any form; always `false` for a variant. */
  exported: boolean;
  /** 1-based line of the member's name. */
  line: number;
}

/** One path a file `use`s, flattened to one per leaf (Rust only). */
export interface ItemUse {
  path: string;
  /** 1-based line of the `use` keyword. */
  line: number;
}

/**
 * Everything one file says about itself.
 *
 * **`missed` is on the wire so a drawing can say what the reader could not see.** *Descer um nível
 * pode esconder detalhe; nunca pode esconder uma costura.* A file drawn as four boxes when it
 * declares forty things tells its owner something false. It is rendered, not logged.
 */
export interface FileItems {
  path: string;
  /** `null` when nobody here reads this language — and then `items` is empty, not absent. */
  reader: "rust" | "typescript" | null;
  items: FileItem[];
  references: ItemReference[];
  missed: string[];
  /** Fields and variants of the shapes in `items`; empty for TypeScript. */
  members?: ItemMember[];
  /** Every path the file `use`s; empty for TypeScript. */
  uses?: ItemUse[];
}

/**
 * What one file declares, read only once somebody opens it.
 *
 * **Its own route and its own query, unlike the junction and the stamps**, which ride on `GET /map`
 * because they answer about the same walk. This reads a single file; folding it into the map
 * would multiply the daemon's largest answer by the size of the project.
 */
export function useFileItems(projectId: string | null, path: string | null) {
  return useQuery({
    queryKey: keys.projects.mapItems(projectId ?? "", path ?? ""),
    queryFn: () =>
      apiFetch<FileItems>(
        `/projects/${encodeURIComponent(projectId ?? "")}/map/items?path=${encodeURIComponent(
          path ?? "",
        )}`,
      ),
    enabled: projectId !== null && projectId !== "" && path !== null && path !== "",
  });
}

/**
 * The intention layer: what a model read out of a spec, waiting for its owner to say yes or no.
 *
 * `kind` really is spelled `countable`/`character` on the wire. The núcleo's own column holds
 * `b`/`c` under a `CHECK`, and translates on the way out on purpose — a list the owner is meant to
 * approve at a glance cannot label its two kinds with letters.
 */

export type DecisionKind = "countable" | "character";

/** Which model reads a spec. See {@link useExtractSpec} for why this is a call-time choice. */
export type Brain = "cloud" | "local";

/** One sentence a model read out of a spec. Field for field off `crate::map_store::Decision`. */
export interface MapDecision {
  id: number;
  spec_slug: string;
  section: string;
  ordinal: number;
  text: string;
  kind: DecisionKind;
  brain: string;
  extracted_at: string;
  /** `null` until the owner answers this line, one way or the other. */
  approved_at: string | null;
}

/**
 * Which specs this project has, named the way the owner reads them.
 *
 * Read once when the mode opens, and not polled, like {@link useProjectMap}.
 */
export function useProjectSpecs(projectId: string | null) {
  return useQuery({
    queryKey: keys.projects.mapSpecs(projectId ?? ""),
    queryFn: () =>
      apiFetch<string[]>(`/projects/${encodeURIComponent(projectId ?? "")}/map/specs`),
    enabled: projectId !== null && projectId !== "",
  });
}

/**
 * The pile nobody has read yet.
 *
 * Not folded into {@link useProjectMap}: the structure layer is derived off disk on every read and
 * the pile is a table somebody writes to. One query invalidated by an approval would re-walk the
 * whole tree to answer a question the tree cannot answer.
 */
export function useMapDecisions(projectId: string | null) {
  return useQuery({
    queryKey: keys.projects.mapDecisions(projectId ?? ""),
    queryFn: () =>
      apiFetch<MapDecision[]>(`/projects/${encodeURIComponent(projectId ?? "")}/map/decisions`),
    enabled: projectId !== null && projectId !== "",
  });
}

/** What {@link useExtractSpec} sends: the document, and which model should read it. */
export interface ExtractSpecInput {
  specSlug: string;
  brain: Brain;
}

/**
 * Ask a model what one spec decided, and get back the whole pile — this extraction's rows landed
 * among whatever was already waiting, which is what the owner reads.
 *
 * `brain` is a parameter and not a setting, because the choice is the owner's per request: asked
 * for `local` on a machine with none configured, the núcleo refuses rather than quietly falling
 * back to the cloud, which would spend money the owner did not agree to.
 */
export function useExtractSpec(projectId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ specSlug, brain }: ExtractSpecInput) =>
      apiFetch<MapDecision[]>(`/projects/${encodeURIComponent(projectId)}/map/extract`, {
        method: "POST",
        body: JSON.stringify({ spec_slug: specSlug, brain }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.projects.mapDecisions(projectId) });
    },
  });
}

/** What {@link useDecideMapLine} sends: the row, and the owner's answer to it. */
export interface DecideMapLineInput {
  id: number;
  approved: boolean;
}

/**
 * The owner's answer to one line.
 *
 * **204, so there is no body** (`post_project_map_decision`) — `void` is the honest type, and
 * `apiFetch` exempts 204 from its JSON parse. `404` means the row was already answered, belonged
 * to another project, or never existed — collapsed deliberately: *that line is not yours to
 * answer now*.
 *
 * **Two keys are invalidated, and the map one is not optional.** An approval moves a line out of
 * the pile *and* into the junction (`map_store::approved` is what `GET /projects/{id}/map` joins
 * against), so a map left holding pre-approval counts would contradict the pile.
 *
 * Both calls are written out even though `keys.projects.map` is a **prefix** of
 * `keys.projects.mapDecisions`: leaning on the nesting would make the pile's refresh break
 * silently when either key moves. {@link useExtractSpec} invalidates only the pile: nothing
 * unapproved is in the junction.
 */
export function useDecideMapLine(projectId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ id, approved }: DecideMapLineInput) =>
      apiFetch<void>(`/projects/${encodeURIComponent(projectId)}/map/decisions/${id}`, {
        method: "POST",
        body: JSON.stringify({ approved }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.projects.mapDecisions(projectId) });
      void queryClient.invalidateQueries({ queryKey: keys.projects.map(projectId) });
    },
  });
}

/** What {@link useGiveStamp} sends: the line, the owner's verdict on it, and whatever they wrote. */
export interface GiveStampInput {
  decisionId: number;
  verdict: Verdict;
  /**
   * Obligatory on `partial` and optional on the other two.
   *
   * `null` and never `""` for *said nothing*, because the two are different and `0118` stores the
   * first as NULL. The daemon trims before it checks, so a note of one space is an empty one.
   */
  note: string | null;
}

/**
 * The owner's verdict on one decision — the one act in this whole mode.
 *
 * **204, so there is no body** (`post_project_map_stamp`) — `void` is the honest type, and
 * `apiFetch` exempts 204 from its JSON parse. Four refusals, each a different thing to tell
 * whoever asked:
 *
 * - `400` — an amber with nothing in its note. The note is the whole of amber. **A surface that
 *   can send this has a defect**: do not offer amber without somewhere to type.
 * - `404` — the decision is not this project's, or nobody approved it, or it never existed. The
 *   daemon collapses the three deliberately, so as not to reveal which ids exist in projects the
 *   caller cannot see.
 * - `503` — git is there and **would not answer**, and the verdict was `settled`. *Está como
 *   quero* is the only verdict the code moving can falsify, so it may not be recorded without
 *   knowing what it is anchored to. **It is transient and the copy has to say *try again*** — do
 *   not blame the person who pressed the button.
 * - `422` — a verdict outside the three: this client sent something {@link Verdict} does not
 *   admit. Not a case a screen writes copy for.
 *
 * **No optimistic update.** The `Standing` that goes with a verdict is decided by a git call and
 * by the join; guessing `watch: "watched"` would put a certain word on screen over an anchor set
 * nobody has read yet. The verdict shows up when the map is read again.
 *
 * **One key invalidated, and it is the map.** A stamp changes nothing about the pile (a decision
 * has to be approved before it can be stamped); that the map key is a *prefix* of the pile's is a
 * shape of `keys.projects`, not an intention here.
 */
export function useGiveStamp(projectId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ decisionId, verdict, note }: GiveStampInput) =>
      apiFetch<void>(`/projects/${encodeURIComponent(projectId)}/map/stamps`, {
        method: "POST",
        body: JSON.stringify({ decision_id: decisionId, verdict, note }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.projects.map(projectId) });
    },
  });
}

/**
 * The silenced pile: everything this project's triager has ever silenced, and why.
 *
 * **Its own query because it is its own route, and always accessible.** Folded into
 * {@link useProjectMap} it would go down with the map, which is derived by walking the project's
 * folder. This route asks nothing of the disk.
 *
 * **Not `ProjectMap.triage` filtered to `"silenced"`, and the difference is the point.** That
 * answers *what is true now* and drops a judgement whose decision has since been stamped, whose
 * code has since moved, or which was retired. This is the record of *what the triager did* and
 * drops none of the three: it is the only mitigation for the triager silencing what it should have
 * shown.
 *
 * Read when the mode opens and not polled: only a triager run writes to this table, and it
 * invalidates this from {@link useTriage}.
 *
 * **Capped by the núcleo, which is why this answers a {@link SilencedPile} and not an array.** The
 * remainder has to reach the screen.
 */
export function useSilencedPile(projectId: string | null) {
  return useQuery({
    queryKey: keys.projects.mapSilenced(projectId ?? ""),
    queryFn: () =>
      apiFetch<SilencedPile>(`/projects/${encodeURIComponent(projectId ?? "")}/map/silenced`),
    enabled: projectId !== null && projectId !== "",
  });
}

/** One file that carried a `§` reference and stopped carrying it. */
export interface Loss {
  /** The path as it was **before** that commit — the file somebody remembers. */
  path: string;
  /** The whole object id, never abbreviated: it is meant to be pasted into `git show`. */
  commit: string;
  /** The committer date, in Unix seconds. */
  at: number;
  subject: string;
  /** Where the file went, when that commit renamed it. `null` when it did not. */
  renamed_to: string | null;
  /** Whether the citation that left named **this** decision's document. */
  declared: boolean;
}

/**
 * Whether a decision with no code was never built, or lost the comment that anchored it (§14).
 *
 * **Six states and not a boolean with a list beside it**, because three of them are refusals.
 * `not_in_window`: *I did not find it* and *I did not search all of it* are different sentences;
 * drawing them alike asserts *this was never built* about a history nobody read to the end.
 */
export type Orphan =
  | { state: "never_named" }
  | { state: "still_named"; paths: string[] }
  | { state: "lost"; losses: Loss[] }
  | { state: "not_in_window"; window: number }
  | { state: "unreadable" }
  | { state: "no_repository" };

/** What {@link useOrphanCheck} asks about: one section of one document. */
export interface OrphanQuestion {
  /** The document, as a decision row carries it. */
  slug: string;
  /**
   * The heading **verbatim**, and never the number read off it.
   *
   * `map_join::section_number` is the one place that knows how one becomes the other; a client
   * sending the number would be a second implementation that can drift from the junction.
   */
  section: string;
}

/**
 * Ask git whether a decision with no code ever had a comment naming it.
 *
 * **A mutation for a GET, on purpose.** *"A pedido, por decisão, e nunca em fundo"*: a `useQuery`
 * would fire on render for every row on the panel, a history walk per line. This never runs until
 * somebody presses.
 *
 * **One hook instance per row**, so each line holds its own answer; a shared mutation would paint
 * one result under whichever row was pressed last.
 *
 * Writes nothing and invalidates nothing: it reads git rather than the daemon's tables.
 *
 * The refusals: `422` for a heading carrying no number (`unnumbered`, where no search could run)
 * and `404` for a document this project does not have. Neither is retried: a refused question does
 * not become a different one.
 */
export function useOrphanCheck(projectId: string) {
  return useMutation({
    mutationFn: ({ slug, section }: OrphanQuestion) =>
      apiFetch<Orphan>(
        `/projects/${encodeURIComponent(projectId)}/map/orphan` +
          `?slug=${encodeURIComponent(slug)}&section=${encodeURIComponent(section)}`,
      ),
    retry: false,
  });
}

/**
 * How a decision's anchor set came to be written down.
 *
 * **Two, and they are not the same claim.** A stamp records whatever the `§` comments produced
 * when a verdict was given — guesses, while bare `§` citations are unattributed. `owner` is a
 * choice about which files a decision's code is. Drawn alike, a guess reads back as a decision.
 */
export type AnchorSource = "stamp" | "owner";

/** Which files one decision's code is, as somebody wrote them down. */
export interface AnchorRecord {
  /** Sorted, repository-relative, forward slashes. Empty means *none are*, said deliberately. */
  paths: string[];
  source: AnchorSource;
  recorded_at: string;
}

/** What {@link useRecordAnchor} sends: one decision, and the files its code is. */
export interface AnchorInput {
  decision_id: number;
  /**
   * Repository-relative paths. **An empty list is legal and is an assertion**, not a cancel: it
   * says the code this decision had is gone, which is a different fact from never having said
   * anything.
   */
  paths: string[];
}

/**
 * Write down which files one decision's code is.
 *
 * **The one act on this map that gives an anchor a memory.** Everything else is derived from `§`
 * comments and recomputed on every read, so a rewritten module deletes the association silently;
 * this turns that into a named alarm.
 *
 * Invalidates the map, and only the map: the record changes the decision's piles, recency and what
 * its stamp expires against, all on that one answer. The silenced pile is untouched.
 *
 * `422` for a path that leaves the project or is not there; `404` for a decision that is not
 * this project's, not approved, or retired. Not retried, for {@link useTriage}'s reason.
 */
export function useRecordAnchor(projectId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ decision_id, paths }: AnchorInput) =>
      apiFetch<void>(`/projects/${encodeURIComponent(projectId)}/map/anchors`, {
        method: "POST",
        body: JSON.stringify({ decision_id, paths }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.projects.map(projectId) });
    },
  });
}

/** What {@link useSetLayer} sends: a module path and its layer, or `null` to clear the override. */
export interface SetLayerInput {
  path: string;
  layer: number | null;
}

/**
 * Move one module to a layer by hand, or clear the move with `layer: null`. Invalidates the map,
 * which carries the layering. `422` for a path outside the project or not a file, `404` for an
 * unknown project. Not retried, for {@link useTriage}'s reason.
 */
export function useSetLayer(projectId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ path, layer }: SetLayerInput) =>
      apiFetch<void>(`/projects/${encodeURIComponent(projectId)}/map/layers`, {
        method: "POST",
        body: JSON.stringify({ path, layer }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({
        queryKey: keys.projects.map(projectId),
      });
    },
  });
}

/**
 * Accept today's import graph as the new layer baseline: the daemon derives the layers again from
 * the tree as it is and replaces the frozen one, so imports that were `new` stop being flagged.
 * The owner's own moves stay. Invalidates the map. Not retried, for {@link useTriage}'s reason.
 */
export function useAcceptLayers(projectId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () =>
      apiFetch<void>(`/projects/${encodeURIComponent(projectId)}/map/layers/baseline`, {
        method: "POST",
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({
        queryKey: keys.projects.map(projectId),
      });
    },
  });
}

/** What {@link useTriage} sends: which brain answers the one question. */
export interface TriageInput {
  brain: Brain;
}

/**
 * Ask a model which of the decisions nobody has stamped deserve their owner's eyes.
 *
 * **No decision id and no spec slug beside the brain, on purpose.** The triager has one scope —
 * everything nobody has stamped — and a route letting a caller name decisions would let it pick
 * the ones whose answer it liked.
 *
 * **The answer is a {@link TriageReport} and never a bare success.** The batch is capped, so
 * `left_over` must reach the screen: a run that truncated in silence reads as *covered
 * everything*.
 *
 * The refusals are `map/extract`'s (same plumbing): `422` for a brain nobody can read, `404` for a
 * project or folder that is not there, `503` for a `local` this machine has no model for — never a
 * quiet fall back to the cloud — and `500` for the daemon's own failure. Deliberately **no `502`**:
 * by the time a model fails, rows have been written, and a status discarding the report would hide
 * work done.
 *
 * **Two keys, and both are written out.** A run changes the judgements on the map and appends to
 * the silenced pile, two answers from two routes; do not lean on `keys.projects.map` being a
 * *prefix* of the pile's key, or the pile silently stops refreshing when someone re-nests them.
 */
export function useTriage(projectId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ brain }: TriageInput) =>
      apiFetch<TriageReport>(`/projects/${encodeURIComponent(projectId)}/map/triage`, {
        method: "POST",
        body: JSON.stringify({ brain }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.projects.map(projectId) });
      void queryClient.invalidateQueries({ queryKey: keys.projects.mapSilenced(projectId) });
    },
  });
}
