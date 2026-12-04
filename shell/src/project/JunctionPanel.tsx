// §spec mapa-do-projeto
import type { Anchored, Junction, MapModule } from "../data/project-map";
import { OrphanCheck } from "./OrphanCheck";
import { pluralWord } from "../lib/plural";
import { Panel, StateView, Tip } from "../ui";

/**
 * The junction: the nodes that do not match.
 *
 * Leads with what nothing in the project claims, the only answer this map is **certain** about
 * (*declared, with no code*).
 *
 * **The asymmetry is the design.** No citation says which document its `§` belongs to, so
 * every *positive* join is a guess and comes back `ambiguous`; negatives are unaffected. So the
 * mismatches lead, and no ambiguous line is ever drawn as a confirmation.
 *
 * **Presentational, fed by the query `ModeMap` already holds.** It reads the map once; a second
 * read here would put two answers to one question on one screen, free to disagree.
 *
 * **One control only.** Nothing here accepts or writes; a verdict is the owner's alone on its own
 * surface. The single button ({@link OrphanCheck}) asks git a question on the rows of
 * *declared, with no code*, because a deleted `§` comment lands a decision there looking like one
 * nobody implemented. It is asked per row and never on render, so opening this issues no request.
 *
 * **No percentage, no single score, no bar**: a collapsed number manufactures false
 * confidence.
 */

export interface JunctionPanelProps {
  junction: Junction;
  /**
   * Whose history the orphan guard asks about. Threaded down rather than read from a route: a second
   * source for the project id would be a second answer to which project is on screen.
   */
  projectId: string;
  /**
   * The modules the junction was joined over, when the caller has them.
   *
   * Only to cross-check one sentence: the sides above derive "nothing cites a section" from
   * `cites`, this panel's empty pile derives it from `unclaimed`. `unclaimed` is by definition the
   * modules with empty `cites`, so a disagreement is shown as a fault in the reading, never as a
   * reassurance.
   */
  modules?: MapModule[];
}

/**
 * How many rows of a pile are drawn before it is summarised.
 *
 * Whatever is cut is counted beside the list: a silent truncation is a defect. The number never
 * leaves the screen; only the rows do.
 */
const ROWS = 12;

/** The first `limit` of a pile, and how many were left out. */
function capped<T>(all: T[], limit = ROWS): { shown: T[]; hidden: number } {
  return { shown: all.slice(0, limit), hidden: Math.max(0, all.length - limit) };
}

export function JunctionPanel({ junction, projectId, modules }: JunctionPanelProps) {
  const { decisions, unclaimed, counts } = junction;

  /*
    The silent pile, split by whether anybody ever wrote down what this decision’s code is.

    `anchor === "silent"` means NO COMMENT names the section, which is a true statement about
    the working tree and says nothing about whether the code exists. Until §14 those were one
    pile, and a decision whose `§` comment a rewrite deleted sat in it looking exactly like one
    nobody ever implemented — §1’s failure happening to the instrument built against §1.

    A record with files in it makes the two tellable apart, so they are told apart. A record
    with NO files stays in the first pile deliberately: *somebody wrote down that none are* is
    a stronger version of the same claim, not a different one.
  */
  const silent = decisions.filter(
    (row) => row.anchor === "silent" && (row.record?.paths.length ?? 0) === 0,
  );
  const lostTheComment = decisions.filter(
    (row) => row.anchor === "silent" && (row.record?.paths.length ?? 0) > 0,
  );
  const unnumbered = decisions.filter((row) => row.anchor === "unnumbered");
  /*
    The two uncertainties `ambiguous` carries, told apart the only way they can be — by `modules`
    against `foreign`, never by the anchor itself. A line named by a readable module is *which
    document did this mean?*; a line named only abroad is *this is code I cannot read*. `join`
    guarantees an ambiguous line has at least one of the two, so these two lists partition it.
  */
  const unattributed = decisions.filter(
    (row) => row.anchor === "ambiguous" && row.modules.length > 0,
  );
  const abroad = decisions.filter(
    (row) => row.anchor === "ambiguous" && row.modules.length === 0 && row.foreign.length > 0,
  );

  return (
    <section aria-label="The junction" className="ws-split">
      {/* The decisions that fail to match, the certain ones first; the code nobody asked for beside them. */}
      <div className="ws-split-main">
        {counts.decisions === 0 ? <NoIntention /> : <Silent rows={silent} projectId={projectId} />}
        {lostTheComment.length > 0 ? <LostTheComment rows={lostTheComment} /> : null}
        {unnumbered.length > 0 ? <Unnumbered rows={unnumbered} /> : null}
        {counts.decisions === 0 ? null : (
          <Plausible total={counts.ambiguous} unattributed={unattributed} abroad={abroad} />
        )}
      </div>
      <div className="ws-split-side">
        <Unclaimed
          paths={unclaimed}
          uncited={modules?.filter((module) => module.cites.length === 0).length ?? null}
        />
        <Missing declared={counts.declared} decisions={counts.decisions} />
      </div>
    </section>
  );
}

/**
 * A project with no specs, answered in words.
 *
 * Says what would make an intention layer exist rather than drawing an empty screen.
 *
 * **Deliberately not a grid of zeros.** A row of `0`s reads as a measurement, and nothing has
 * been measured: there is no decision to check.
 */
function NoIntention() {
  return (
    <Panel title="What does not match">
      <StateView
        kind="empty"
        size="inline"
        title="Nothing to read the structure against"
        detail="No decision approved yet. Extract a spec behind the Specs door."
      />
    </Panel>
  );
}

/**
 * *Declared, with no code*, and the headline of this panel.
 *
 * **The one thing here the map is certain about.** Positive joins are guesses about which
 * document a bare `§` meant; if nothing names a section at all, nothing claims it under any
 * document.
 *
 * The empty case is a sentence and never a blank area (a blank reads as a pass, and nothing here
 * has compared code to what a decision says).
 */
function Silent({ rows, projectId }: { rows: Anchored[]; projectId: string }) {
  if (rows.length === 0) {
    return (
      <Panel
        title="Declared, with no code"
        tip={
          <Tip
            name="About this result"
            persist
            tip="No approved decision is declared with no code right now: every section that could be looked for was named by something. That is not a pass: how firmly it is named is below, and none of it has read a line of code against what a decision actually says."
          />
        }
      >
        <p className="ws-map-quiet">No approved decision is declared with no code.</p>
      </Panel>
    );
  }

  const { shown, hidden } = capped(rows);

  return (
    <Panel
      title="Declared, with no code"
      aside={<span className="ws-figure">{rows.length}</span>}
      tip={
        <Tip
          name="About this pile"
          persist
          tip="Approved decisions that nothing in this project names. It is the one answer here the map is certain about: a section no file names anywhere is claimed under no document, whichever document each bare § was meant to point at."
        />
      }
    >
      <ul aria-label="Decisions nothing names" className="ws-list">
        {shown.map((row) => (
          <Line key={row.decision_id} row={row}>
            <OrphanCheck projectId={projectId} row={row} />
          </Line>
        ))}
      </ul>
      {hidden > 0 ? <Hidden count={hidden} /> : null}
    </Panel>
  );
}

/**
 * Decisions whose code somebody wrote down, and whose `§` comment is gone.
 *
 * **This pile is the point of `map_anchors`.** Without it these rows sit in *declared, with no
 * code*, indistinguishable from a decision nobody implemented, though here an anchor was deleted.
 *
 * **Kept out of the pile above**, as `Unnumbered` is: *nothing claims this* is a report, and
 * here a recorded row does claim it.
 *
 * It says nothing about whether the deletion was deliberate: the parser reads `§7.1` in *this
 * implements §7.1* and in *as §7.1 explains* alike. It hands over a file to go and look at.
 */
function LostTheComment({ rows }: { rows: Anchored[] }) {
  const { shown, hidden } = capped(rows);

  return (
    <Panel
      title="Comment gone"
      aside={<span className="ws-figure">{rows.length}</span>}
      tip={
        <Tip
          name="About this pile"
          persist
          tip={`${rows.length} ${pluralWord(rows.length, "decision", "decisions")} ${pluralWord(rows.length, "has", "have")} files written down and no comment naming them any more. The § that anchored each of these is gone from the code. The files are still here because somebody wrote them down, which is the only reason these rows are not sitting above looking like decisions nobody ever implemented. Whether the comment went on purpose is for you to say. Nothing here read a line of code.`}
        />
      }
    >
      <ul aria-label="Decisions whose comment is gone" className="ws-list">
        {shown.map((row) => (
          <Line key={row.decision_id} row={row} paths={row.record?.paths ?? []} />
        ))}
      </ul>
      {hidden > 0 ? <Hidden count={hidden} /> : null}
    </Panel>
  );
}

/**
 * A decision whose heading carried no number, so nothing could be looked for.
 *
 * **Kept out of the pile above.** *Nothing claims this* is the report of a search, and here no
 * search ran: showing it as having no code would report a search that never happened.
 */
function Unnumbered({ rows }: { rows: Anchored[] }) {
  const { shown, hidden } = capped(rows);

  return (
    <Panel
      title="No number to look for"
      aside={<span className="ws-figure">{rows.length}</span>}
      tip={
        <Tip
          name="About this pile"
          persist
          tip={`${rows.length} approved ${pluralWord(rows.length, "line", "lines")} came from a heading with no number, so there was nothing to look for. They are counted apart from the pile above rather than folded into it: calling them code-less would report a search that never ran.`}
        />
      }
    >
      <ul aria-label="Decisions whose heading carried no number" className="ws-list">
        {shown.map((row) => (
          <Line key={row.decision_id} row={row} />
        ))}
      </ul>
      {hidden > 0 ? <Hidden count={hidden} /> : null}
    </Panel>
  );
}

/**
 * *Code nobody asked for*: the pile that grows inside a plan nobody read to the end.
 *
 * Read off `unclaimed` and never off `declares`: a file holding a bare `§` with no number
 * gestures at a section it never names, and a module whose sibling test names what it proves is
 * claimed by that test.
 *
 * Drawn even when no decision has been approved, because this number is derived from the code
 * alone, so it never shows a blank screen.
 */
function Unclaimed({ paths, uncited }: { paths: string[]; uncited: number | null }) {
  if (paths.length === 0) {
    if (uncited !== null && uncited > 0) {
      return (
        <Panel title="Nobody asked for">
          <p className="ws-map-quiet">
            <span className="ui-wrong">
              The junction lists no module nobody asked for, yet {uncited}{" "}
              {pluralWord(uncited, "module names", "modules name")} no section at all.
            </span>{" "}
            A fault in the reading, not in your code: report it.
          </p>
        </Panel>
      );
    }
    return (
      <Panel title="Nobody asked for">
        <p className="ws-map-quiet">Every module this reader could read names a spec section.</p>
      </Panel>
    );
  }

  const { shown, hidden } = capped(paths);

  return (
    <Panel
      title="Nobody asked for"
      aside={<span className="ws-figure">{paths.length}</span>}
      tip={
        <Tip
          name="About this pile"
          persist
          tip={`${pluralWord(paths.length, "module", "modules")} nobody asked for. They name no spec section at all, and neither does whatever tests them: code nobody asked for, the pile that fills up inside a plan nobody read to the end.`}
        />
      }
    >
      <ul aria-label="Modules nobody asked for" className="ws-list">
        {shown.map((path) => (
          <li key={path} className="ws-li" title={path}>
            <span className="ws-li-name ws-mono">{path}</span>
          </li>
        ))}
      </ul>
      {hidden > 0 ? <Hidden count={hidden} /> : null}
    </Panel>
  );
}

/**
 * The joins that are only plausible, in two kinds that never share a sentence.
 *
 * A `§` in a file is a number and nothing else, so a section named by code is a *candidate*
 * for a decision, not a match.
 *
 * The other kind is a different doubt: the section is named only by files in a language this map
 * cannot read (the sidecars). Two amounts of not-knowing get two sentences, because one sentence
 * for both hands the reader the weaker claim for each.
 */
function Plausible({
  total,
  unattributed,
  abroad,
}: {
  total: number;
  unattributed: Anchored[];
  abroad: Anchored[];
}) {
  if (total === 0) {
    return (
      <Panel title="Only plausible">
        <p className="ws-map-quiet">Nothing here is joined to code on a guess right now.</p>
      </Panel>
    );
  }

  const named = capped(unattributed);
  const overseas = capped(abroad);

  return (
    <Panel
      title="Only plausible"
      aside={<span className="ws-figure">{total}</span>}
      tip={
        <Tip
          name="About this pile"
          persist
          tip={`${total} ${pluralWord(total, "join that is", "joins that are")} only plausible: a guess, shown because it might be the join, and never counted as one.`}
        />
      }
    >
      {unattributed.length > 0 ? (
        <div className="ws-map-sub">
          <div className="ws-map-sub-head">
            <span className="ws-eyebrow">Names no document</span>
          <Tip
            name="About joins that name no document"
            persist
            tip="Code names the section, and never says which document the section belongs to. A § in a file is a number and nothing else, so it may just as easily be another document&rsquo;s section of the same number. Until a citation carries a document slug, each of these is a guess, shown because it might be the join, and never counted as one."
          />
          </div>
          <ul aria-label="Joins whose citation names no document" className="ws-list">
            {named.shown.map((row) => (
              <Line key={row.decision_id} row={row} paths={row.modules} />
            ))}
          </ul>
          {named.hidden > 0 ? <Hidden count={named.hidden} /> : null}
        </div>
      ) : null}

      {abroad.length > 0 ? (
        <div className="ws-map-sub">
          <div className="ws-map-sub-head">
            <span className="ws-eyebrow">Unreadable code</span>
          <Tip
            name="About joins from unreadable code"
            persist
            tip="Named only by code this map cannot read yet: the Go sidecars. Something in there points at the section; nothing here can open the file and say what it does with it. That is a different amount of not-knowing from the one above, and it is deliberately not the same sentence."
          />
          </div>
          <ul aria-label="Joins named only by code this map cannot read" className="ws-list">
            {overseas.shown.map((row) => (
              <Line key={row.decision_id} row={row} paths={row.foreign} />
            ))}
          </ul>
          {overseas.hidden > 0 ? <Hidden count={overseas.hidden} /> : null}
        </div>
      ) : null}
    </Panel>
  );
}

/**
 * What this panel cannot see, said rather than left to be assumed.
 *
 * There are four derived states and two of them mean *the triager looked*. A panel drawing
 * four would answer the triager's question and the junction's with one voice, which must not happen,
 * so this panel draws two and points at the one that owns the other two.
 *
 * The second paragraph is read off the payload rather than asserted: `declared` is the only
 * state that means certain, and it needs a citation naming its own document.
 */
function Missing({ declared, decisions }: { declared: number; decisions: number }) {
  return (
    <div className="ws-map-sub-head ws-map-cannot">
      <span className="ws-eyebrow">What this panel cannot see</span>
        <Tip
          name="About what this panel cannot see"
          persist
          tip={
            <>
              <span>
                The map derives four states for a decision and this panel draws two of them. The
                other two (waiting on you, and silenced) both mean a triager looked at a node and
                formed an opinion about it, and they are behind the Triage door. Nothing on this
                panel says whether anybody looked.
              </span>{" "}
              {decisions === 0 ? null : declared === 0 ? (
                <span>
                  No decision here is confirmed either. That state needs a citation that names its
                  own document, and nothing this map read carries one yet, so every join above is a
                  guess, while every decision with no code is sound.
                </span>
              ) : (
                <span>
                  A readable module names the section and names the document for each confirmed
                  decision. Those are the only ones here that are certain, and everything else above
                  is a guess or an absence.
                </span>
              )}{" "}
              <span>
                Nothing on this panel is a verdict. Whether the code is what you wanted is yours to
                say, and no count decides it.
              </span>
            </>
          }
        />
      {decisions === 0 || declared === 0 ? null : (
        <span className="ws-li-meta">
          {declared} {pluralWord(declared, "decision is", "decisions are")} confirmed.
        </span>
      )}
    </div>
  );
}

/**
 * One decision, in the document's own words.
 *
 * The heading and the document slug sit above the sentence the model pulled out, because *line 3
 * of that document* is how the owner refers to a decision. Never a summary.
 */
function Line({
  row,
  paths = [],
  children,
}: {
  row: Anchored;
  paths?: string[];
  /**
   * Whatever the pile this row belongs to hangs off it. A slot rather than a flag, so this does
   * not grow a branch per pile. `Unnumbered` deliberately passes nothing: its rows carry no
   * section number, so the orphan question cannot be put about them.
   */
  children?: React.ReactNode;
}) {
  const named = capped(paths, 4);

  return (
    <li className="ws-li ws-map-line">
      <div className="ws-map-line-head">
        <span className="ws-map-line-section">{row.section}</span>
        <span className="ws-map-line-slug">{row.spec_slug}</span>
        <span className="ws-map-line-end">{row.kind}</span>
      </div>
      <p className="max-w-prose text-sm text-text">{row.text}</p>
      {paths.length > 0 ? (
        <p className="font-mono text-xs text-text-faint">
          {named.shown.join(" · ")}
          {named.hidden > 0 ? ` · and ${named.hidden} more not shown` : ""}
        </p>
      ) : null}
      {children}
    </li>
  );
}

/**
 * What a capped list left out.
 *
 * Rows are cut, the number never is: the count above the list is always the total.
 */
function Hidden({ count }: { count: number }) {
  return (
    <p className="ws-map-more">
      {count} more not shown.
    </p>
  );
}
