// §spec mapa-do-projeto
import { DAEMON_NAME } from "../copy";
import { useState, type ReactNode } from "react";
import { isApiRefusal } from "../data/client";
import {
  useSilencedPile,
  useTriage,
  type Age,
  type Anchored,
  type Brain,
  type Held,
  type Junction,
  type Recency,
  type Silencing,
  type TriageCounts,
  type TriageReport,
} from "../data/project-map";
import { pluralWord } from "../lib/plural";
import { Button, ErrorNote, Inset, RelativeTime, SectionTitle, Segmented, Tip } from "../ui";
import { GiveStamp } from "./GiveStamp";

/**
 * The triager: what a model thought was worth the owner's eyes, and what it decided was not.
 *
 * The third axis. `JunctionPanel` says what can be known without anybody looking, `StampsPanel`
 * what the owner said, and this what a **model** thought; §5 refuses to flatten the three.
 *
 * **This panel owns two of §5.1's four derived states** (*à espera*, *silenciado*) **and draws
 * neither of the other two**, which `JunctionPanel` already draws.
 *
 * **Nothing here is drawn in a colour (§6.1).** A silence is a claim about the **triager**, never
 * the code, so it has no positive visual weight; every pile is announced by its own heading and
 * sentence.
 *
 * **A silence buys exactly one thing: not being in §5.3's `J`.** It does not leave `K` (§5.1:
 * nobody looked, not green), and the panel says so in words where a shrinking queue could be
 * mistaken for progress.
 *
 * **The reason and the model are on the row, never behind a hover.** §6.2: a triager that
 * silences wrongly is a bug that is only fixable if visible, and §13 rates it a real residual
 * risk whose only mitigation is this pile staying visible.
 *
 * **No percentage, no bar, no score** (§12). Every number below keeps the words that say which
 * fact it is.
 */

export interface TriagePanelProps {
  projectId: string;
  /** The decisions, already in §10's order — the núcleo sorts before it answers. */
  junction: Junction;
  /** What the triager said, keyed by `decision_id` **as a string**, because JSON keys are strings. */
  triage: Record<string, Held>;
  /** §5.3's `K` and `J`, tallied by the núcleo and never recomputed here. */
  counts: TriageCounts;
  /** §10's ordering, and how far the walk that produced it could see. */
  recency: Recency;
  /**
   * When the triager last answered anything here, or `null` if it never has.
   *
   * A fact, not an inference from two empty piles: those describe what is true NOW, and a run
   * whose answers have since gone stale empties them too.
   */
  lastTriagedAt: string | null;
}

/**
 * How many rows of a pile are drawn before it is summarised.
 *
 * The number `JunctionPanel` and `StampsPanel` use, deliberately its own constant so a different
 * cap in one does not move the others. Whatever is cut is counted out loud beside it.
 */
const ROWS = 12;

/** The first `limit` of a pile, and how many were left out. */
function capped<T>(all: T[], limit = ROWS): { shown: T[]; hidden: number } {
  return { shown: all.slice(0, limit), hidden: Math.max(0, all.length - limit) };
}

/** A decision and what the triager said about it, which is the only pairing this panel draws. */
interface Judged {
  row: Anchored;
  held: Held;
}

export function TriagePanel({
  projectId,
  junction,
  triage,
  counts,
  recency,
  lastTriagedAt,
}: TriagePanelProps) {
  const pile = useSilencedPile(projectId);

  /*
    `String(id)` and not `id`. The núcleo sends a `BTreeMap<i64, _>` and JSON object keys are
    strings, so a numeric lookup reads `undefined` for every row on screen while typechecking
    perfectly — a panel that looks like it measured something and measured nothing.

    A decision with no judgement is simply absent from these two piles, which is what it is: the
    núcleo has already dropped the judgements that no longer describe this map, and what is left
    over is *nobody asked yet, or the answer went stale*. That is the untriaged number below.
  */
  const judged: Judged[] = junction.decisions.flatMap((row) => {
    const held = triage[String(row.decision_id)];
    return held === undefined ? [] : [{ row, held }];
  });
  const flagged = judged.filter((pair) => pair.held.judgement === "flagged");
  const silenced = judged.filter((pair) => pair.held.judgement === "silenced");

  /*
    §6.2's pile minus what the two lists above already show, and the subtraction is the whole
    reason both exist. `GET /map` answers *what is true now* and therefore drops a judgement whose
    decision has since been stamped, whose anchor code has since moved, or whose decision was
    retired; `GET /map/silenced` answers *what the triager did* and drops none of the three. Each of
    those is a silencing worth MORE afterwards rather than less — a stamp is the evidence the
    silence was premature — so they are shown, under a heading that says why they are not above.

    Keyed on the decision AND on being the newest row for it, because the pile is every silencing
    ever written: a decision silenced twice has one current row up there and an older one down here,
    and dropping the older one by decision id would delete a record §6.2 asks for by name — *"a
    razão de **cada** silenciamento"*.
  */
  const met = new Set<number>();
  const superseded = (pile.data?.rows ?? []).filter((entry) => {
    const newest = !met.has(entry.decision_id);
    met.add(entry.decision_id);
    return !(newest && triage[String(entry.decision_id)]?.judgement === "silenced");
  });

  /*
    A fact, read off one field, and no longer inferred from two empty piles. The inference was
    wrong in a way nothing on screen would have shown: `triage` and the silenced pile both describe
    what is true NOW, so a run that flagged everything and whose answers have since gone stale
    empties both — and the panel would have said *never run* over a project that had been triaged
    that morning. It hedged in words because that was the strongest true sentence available to it;
    the núcleo answers the question now, so the hedge is gone.
  */
  const neverRun = lastTriagedAt === null;

  return (
    <section aria-label="The triager" className="flex flex-col gap-6">
      <SectionTitle level={2}>
        <Tip tip="A model reads one decision at a time, with the mechanical evidence beside it, and answers a single question: does this deserve your eyes? It may say yes, or silence with a reason on record. It may never turn anything green: that is your word.">
          What a model thought was worth your eyes
        </Tip>
      </SectionTitle>

      {neverRun ? (
        <p
          className="text-sm text-text-muted"
          title="Nothing below is an empty pile a model looked at and found nothing in: nothing has been looked at."
        >
          The triager has never run on this project.
        </p>
      ) : (
        <p
          className="text-xs text-text-muted"
          title="Everything below is that answer read against the code as it stands now, which is why a judgement can be here, gone, or unchecked."
        >
          The triager last answered <RelativeTime at={lastTriagedAt} />.
        </p>
      )}

      <Run projectId={projectId} />

      <Ordering window={recency.window} />

      {flagged.length > 0 ? (
        <Flagged projectId={projectId} rows={flagged} recency={recency} />
      ) : null}
      {silenced.length > 0 ? <Silenced rows={silenced} recency={recency} /> : null}

      <Debt counts={counts} />

      <Record query={pile} superseded={superseded} />
    </section>
  );
}

/** The two brains a triage can be paid for with, in the order they are offered. */
const BRAINS: Brain[] = ["cloud", "local"];

/**
 * The run, and the brain that pays for it.
 *
 * **The brain is chosen here, per press, and is never a setting** (as in `ExtractSpec`): a setting
 * would turn the núcleo's refusal to substitute one brain for another into a permanent default.
 * `cloud` is preselected because this machine is certain to be able to serve it.
 *
 * **This costs one model call per decision**, so say so before the press. The núcleo caps the
 * batch, which is why the report below has to be read rather than glanced at.
 */
function Run({ projectId }: { projectId: string }) {
  const [brain, setBrain] = useState<Brain>("cloud");
  const triage = useTriage(projectId);

  return (
    <div className="flex flex-col gap-3">
      <Segmented
        label="Which brain triages"
        value={brain}
        options={BRAINS.map((candidate) => ({
          value: candidate,
          label: candidate,
          disabled: triage.isPending,
        }))}
        onChange={setBrain}
      />
      <div>
        <Button
          disabled={triage.isPending}
          onClick={() => triage.mutate({ brain })}
          title={
            brain === "cloud"
              ? "The cloud brain answers through the CLI installed on this machine. One question per decision, billed, and the decisions leave the machine."
              : `The local brain answers through the model on this machine. Nothing leaves and nothing is billed; without such a model the ${DAEMON_NAME} refuses rather than asking the cloud.`
          }
        >
          Run the triager with the {brain} brain
        </Button>
      </div>

      {/*
        Said out loud, for `ExtractSpec`'s reason: the route is synchronous and a batch of model
        calls is minutes, so a surface that went quiet would look broken at exactly the moment it is
        working.
      */}
      {triage.isPending ? (
        <p
          className="text-xs text-text-muted"
          title="One question per decision; the answer arrives only when the batch has finished."
        >
          Asking the {brain} brain…
        </p>
      ) : null}

      {triage.isError ? <Failed error={triage.error} /> : null}
      {triage.isSuccess && triage.data !== undefined ? <Report report={triage.data} /> : null}
    </div>
  );
}

/**
 * What the run did, and — the half that is easy to leave out — what it did **not**.
 *
 * **Every count gets a sentence, and `left_over` gets one whether or not anything was left over.**
 * The batch is capped and normally saturated; a run that truncated silently reads as *covered
 * everything* (§1's failure), so the cap sentence is unconditional.
 *
 * **`unreadable` and `unanswered` never share a line**: an unparseable answer needs the question
 * rewritten, a failed run needs the machine looked at.
 *
 * **And *nothing was stale* is not *there was nothing to look at*.**
 */
function Report({ report }: { report: TriageReport }) {
  const lines: string[] = [];

  lines.push(
    report.in_scope === 0
      ? "Nothing in scope: every approved decision already carries a verdict of yours."
      : `${report.in_scope} ${pluralWord(report.in_scope, "decision", "decisions")} in scope.`,
  );
  if (report.already_current > 0) {
    lines.push(
      `${report.already_current} already carried a judgement, so nothing was spent on them.`,
    );
  }
  lines.push(
    report.judged === 0
      ? "Nothing new was judged."
      : `${report.judged} ${pluralWord(report.judged, "was", "were")} answered and written down.`,
  );
  if (report.unreadable > 0) {
    lines.push(
      `${report.unreadable} came back unreadable; each was written down as a flag by NucleOS.`,
    );
  }
  if (report.unanswered > 0) {
    lines.push(
      `${report.unanswered} got no answer: the run itself failed on them.`,
    );
  }
  if (report.unreadable_anchors > 0) {
    lines.push(
      `${report.unreadable_anchors} were skipped: git would not say what their anchor code is.`,
    );
  }
  if (report.vanished > 0) {
    lines.push(
      `${report.vanished} stopped being decisions this map holds before the write.`,
    );
  }
  lines.push(
    report.left_over === 0
      ? "Nothing was left over."
      : `${report.left_over} left over: the batch cap stopped the run. Run it again for the next batch.`,
  );

  return (
    <ul aria-label="What the run did" className="flex max-w-prose flex-col gap-1">
      {lines.map((line) => (
        <li key={line} className="text-xs text-text-muted">
          {line}
        </li>
      ))}
    </ul>
  );
}

/**
 * Why the run did not happen, as what it actually was.
 *
 * **503 gets its own sentence**: it is the núcleo refusing to substitute one brain for another,
 * and folded into a generic failure it would read as a broken daemon.
 *
 * **There is deliberately no 502 here**: by the time a model fails, rows have been written, so
 * the route answers `200` with a report that says how many failed.
 */
function Failed({ error }: { error: unknown }) {
  if (!isApiRefusal(error)) {
    return <ErrorNote>The {DAEMON_NAME} gave no reply, so nothing was triaged and nothing was recorded.</ErrorNote>;
  }

  const sentence =
    error.status === 503
      ? "This machine has no local model configured. Nothing was sent to the cloud."
      : error.status === 404
        ? "This project is not there any more, or its folder cannot be read."
        : error.status === 422
          ? `The ${DAEMON_NAME} could not read which brain was asked for.`
          : error.detail;

  return <ErrorNote>{sentence}</ErrorNote>;
}

/**
 * §10's ordering, and the honest sentence about how far it can see.
 *
 * Order is by recency of the anchor code's last change, a fact of git. One walk of the log makes
 * that cheap and the window makes it approximate: everything older than the window ties, and so
 * does everything with nothing to move. Say so, or the tail reads as measured as the head.
 */
function Ordering({ window }: { window: number | null }) {
  if (window === null) {
    return (
      <p
        className="text-xs text-text-muted"
        title="Git would not say when anything last moved, so this is the map's own order, by document and line. Read it again in a moment."
      >
        Not ordered by recency.
      </p>
    );
  }
  return (
    <p
      className="text-xs text-text-muted"
      title="One walk of the git log is the whole of what this order knows: code that moved a thousand commits ago and code that never moved sort the same."
    >
      Ordered by the last {window} commits.
    </p>
  );
}

/**
 * §5.1's *à espera*: the decisions a model thought deserve the owner's eyes.
 *
 * **The only pile on this panel carrying the verdict control.** §5.3 takes a flagged decision out
 * of `K`, so `StampsPanel` stops drawing it, and a flag with nowhere to answer it would be a nag.
 * The silenced pile deliberately has none: those rows are still in the debt and `StampsPanel`
 * still draws them, and two stamping controls for one decision on one screen is the confusion
 * this mode removes.
 *
 * **The way out is a stamp and never a dismissal.** A flag stays until its anchor code moves; the
 * answer is §5.2's *a meio, e eu sei*, which converts a *não sabia* into a *sabia*. A dismiss
 * button would keep the *não sabia* and make it quiet, and a fourth verdict would widen §5.2.
 */
function Flagged({
  projectId,
  rows,
  recency,
}: {
  projectId: string;
  rows: Judged[];
  recency: Recency;
}) {
  const { shown, hidden } = capped(rows);

  return (
    <div className="flex flex-col gap-2">
      <SectionTitle>
        The triager asked for your eyes
      </SectionTitle>
      <p
        className="text-xs text-text-muted"
        title="Something looked odd to the model: never that anything is wrong, and never that anything is right. There is no dismiss; a flag you decided is noise leaves through 'part-way, and I know', with a note."
      >
        {rows.length} {pluralWord(rows.length, "decision", "decisions")}
      </p>
      <Banded rows={shown} recency={recency} label="Decisions the triager flagged">
        {(pair) => <GiveStamp projectId={projectId} row={pair.row} />}
      </Banded>
      {hidden > 0 ? <Hidden count={hidden} /> : null}
    </div>
  );
}

/**
 * §5.1's *silenciado*: what a model decided is not worth the owner's time.
 *
 * **Not a verdict, not a colour, and not progress.** §6.1: this may not share a green with a
 * stamp. §13 rates a triager silencing what it should show a real residual risk, mitigated only by
 * this staying readable, so the reason and the model are on every row.
 */
function Silenced({ rows, recency }: { rows: Judged[]; recency: Recency }) {
  const { shown, hidden } = capped(rows);

  return (
    <div className="flex flex-col gap-2">
      <SectionTitle>
        Silenced, which is not a verdict
      </SectionTitle>
      <p
        className="text-xs text-text-muted"
        title="A claim about the triager and nothing else: nobody looked. Still counted in the debt below. Read them to judge whether the triager is any good."
      >
        {rows.length} {pluralWord(rows.length, "decision", "decisions")} · Not green
      </p>
      <Banded rows={shown} recency={recency} label="Decisions the triager silenced" />
      {hidden > 0 ? <Hidden count={hidden} /> : null}
    </div>
  );
}

/**
 * §5.3's `K`, said where a reader is most likely to mistake a shrinking queue for progress.
 *
 * **`unseen` and never `untriaged`.** A silence does not leave `K` (§5.1: nobody looked, not
 * green), so it is still debt. Printing `untriaged` would show the debt collapsing to zero over a
 * backlog nobody has read.
 *
 * The header of `StampsPanel` prints this same number deliberately: it is one field read twice, so
 * they cannot disagree, and this is where somebody has just watched a queue empty.
 */
function Debt({ counts }: { counts: TriageCounts }) {
  /*
    `unchecked` is in the guard as well as in the body, and it is not the same population as the
    three above it: it is a subset of `flagged + silenced`, so a project whose every judgement is a
    flag has `unseen` at zero and can still be holding judgements nothing could re-verify. Gating
    the whole block on the debt figure dropped that number silently — which is a count of what this
    map could not confirm, disappearing exactly when there is least else on screen to notice it by.
  */
  if (counts.unseen === 0 && counts.unchecked === 0) return null;

  return (
    <div className="flex flex-col gap-1">
      {counts.unseen > 0 ? (
        <p
          className="text-xs text-text-muted"
          title="This is the debt. It is meant to be uncomfortable, and nothing on this panel makes it smaller."
        >
          {`${counts.unseen} ${pluralWord(counts.unseen, "decision", "decisions")} nobody has ever given a verdict on.`}
        </p>
      ) : null}
      {counts.silenced > 0 ? (
        <p
          className="text-xs text-text-muted"
          title="Silencing buys one thing: not being in the queue on your desk. It never buys having been looked at."
        >
          {counts.silenced} of them silenced by the triager.
        </p>
      ) : null}
      {counts.untriaged > 0 ? (
        <p
          className="text-xs text-text-muted"
          title="Never asked about, or asked about before their code moved, which makes the old answer an opinion of a file it never saw."
        >
          {counts.untriaged} of them carry no judgement.
        </p>
      ) : null}
      {counts.unchecked > 0 ? (
        <p
          className="text-xs text-text-muted"
          title="Git would not say what their anchor code is. They still count where they are; what is missing is the confirmation that they are still about the same thing."
        >
          {counts.unchecked} of the judgements above could not be re-checked.
        </p>
      ) : null}
    </div>
  );
}

/**
 * §6.2's pile, minus what the map itself is still holding.
 *
 * **Two doors onto one table, and neither may look like the other.** `GET /map` answers *what is
 * true now* and drops a judgement whose decision was stamped, whose code moved, or which was
 * retired. This one answers *what the triager did* and drops none, because each of those makes a
 * silencing worth **more** (a stamp is evidence the silence was premature).
 *
 * Its own query, so a map that failed to read a project's folder does not take §6.2's *sempre
 * acessível* down with it.
 */
function Record({
  query,
  superseded,
}: {
  query: ReturnType<typeof useSilencedPile>;
  superseded: Silencing[];
}) {
  if (query.isError) {
    return (
      <p
        className="text-xs text-text-faint"
        title="What is above is what the map itself is holding, which is less than the whole record."
      >
        The {DAEMON_NAME} could not say what the triager has silenced.
      </p>
    );
  }
  if (query.data === undefined) {
    return <p className="text-xs text-text-faint">Reading what the triager has silenced…</p>;
  }
  const { rows, total } = query.data;
  if (total === 0) return null;

  // What the núcleo's own cap left out, kept apart from this panel's cap: the route stops at
  // `SILENCED_PAGE` and this list at twelve, and one "and N more" would suggest the rest is one
  // click away when part of it was never sent.
  const uncollected = Math.max(0, total - rows.length);
  const { shown, hidden } = capped(superseded);

  return (
    <div className="flex flex-col gap-2 border-t border-border pt-4">
      <SectionTitle>
        Every silencing this project has ever had
      </SectionTitle>
      <p
        className="text-xs text-text-muted"
        title="The list above is only the ones that still describe the map. One about a decision you have since stamped, code that has moved, or a retired decision is worth reading more afterwards, not less."
      >
        {total} {pluralWord(total, "silencing is", "silencings are")} on record.
      </p>
      {/*
        The núcleo's cap, said unconditionally. §6.2 asks for the pile to be *sempre acessível* and
        the route answers the newest page of it, so the sentence a reader needs is not *here is the
        pile* but *here is how much of it this is* — the same bargain the run's `left_over` strikes,
        and the reason the payload carries a total that is not the length of what it sent.
      */}
      <p className="max-w-prose text-xs text-text-faint">
        {uncollected === 0
          ? "All of them are on this reading."
          : `${uncollected} older ${pluralWord(uncollected, "one is", "ones are")} not on this reading: the daemon answers the newest ${rows.length} and keeps the rest.`}
      </p>
      {superseded.length === 0 ? (
        <p className="text-xs text-text-muted">Nothing here that is not above.</p>
      ) : (
        <>
          <div
            role="group"
            aria-label="Silencings this map no longer holds"
            className="flex flex-col gap-2"
          >
            <ul className="flex flex-col gap-2">
              {shown.map((entry) => (
                <Inset as="li" key={`${entry.decision_id}-${entry.computed_at}`}>
                  <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
                    <span className="text-xs text-text-muted">{entry.section}</span>
                    <span className="truncate font-mono text-xs text-text-faint">
                      {entry.spec_slug}
                    </span>
                    <span className="ml-auto text-xs text-text-faint">
                      <RelativeTime at={entry.computed_at} />
                    </span>
                  </div>
                  <p className="max-w-prose text-sm text-text">{entry.text}</p>
                  <p className="max-w-prose text-sm text-text">{entry.reason}</p>
                  {/*
                    `false`, and stated rather than read off a field, because the field is gone from
                    this payload and its absence is the correction: `unreadable_flag` may only ever
                    reach *flagged* and this route answers the silenced, so no row here can carry the
                    daemon's mark. A field that can never be true is a promise somebody eventually
                    relies on — and it was being relied on for the wrong pile, while the flags, which
                    can carry the mark, had nothing.
                  */}
                  <Whose model={entry.model} machineWritten={false} />
                  {entry.retired ? (
                    <p
                      className="text-xs text-text-muted"
                      title="The silencing is kept: a record deleted by its own subject is not one."
                    >
                      Retired: no longer in the map.
                    </p>
                  ) : null}
                </Inset>
              ))}
            </ul>
          </div>
          {hidden > 0 ? <Hidden count={hidden} /> : null}
        </>
      )}
    </div>
  );
}

/**
 * One pile, cut into the bands §10's ordering actually produces.
 *
 * **A tie has to render as a tie.** Many decisions share one timestamp, and a flat ranked list
 * would imply an ordering that is not there, so what is drawn is bands of equal recency.
 *
 * The four silences behind the timestamps get four different sentences, because they are four
 * different facts: not moved lately, nothing to move, named only where this map cannot read, and
 * git would not say.
 *
 * Grouped by band rather than by consecutive run, because `Unanchored` and `ForeignOnly` share a
 * rank in the núcleo's sort and interleave: run-based banding would cut them into a dozen
 * one-row bands.
 */
function Banded({
  rows,
  recency,
  label,
  children,
}: {
  rows: Judged[];
  recency: Recency;
  label: string;
  children?: (pair: Judged) => ReactNode;
}) {
  const bands: { key: string; age: Age; rows: Judged[] }[] = [];
  const index = new Map<string, { key: string; age: Age; rows: Judged[] }>();
  for (const pair of rows) {
    // Absent is impossible (`ages` is built from these decisions); `unknown` is the safe fallback
    // because it claims nothing about git.
    const age = recency.ages[String(pair.row.decision_id)] ?? { state: "unknown" };
    const key = age.state === "moved" ? `moved:${age.at}` : age.state;
    let band = index.get(key);
    if (band === undefined) {
      band = { key, age, rows: [] };
      index.set(key, band);
      bands.push(band);
    }
    band.rows.push(pair);
  }

  return (
    <div role="group" aria-label={label} className="flex flex-col gap-3">
      {bands.map((band) => (
        <div key={band.key} className="flex flex-col gap-2">
          <BandSentence age={band.age} count={band.rows.length} window={recency.window} />
          <ul className="flex flex-col gap-2">
            {band.rows.map((pair) => (
              <Line key={pair.row.decision_id} pair={pair}>
                {children?.(pair)}
              </Line>
            ))}
          </ul>
        </div>
      ))}
    </div>
  );
}

/** What one band of equal recency is, in the words that fact deserves. */
function BandSentence({ age, count, window }: { age: Age; count: number; window: number | null }) {
  const style = "max-w-prose text-xs text-text-faint";

  if (age.state === "moved") {
    const at = new Date(age.at * 1000).toISOString();
    if (count === 1) {
      return (
        <p className={style}>
          Anchor code last moved <RelativeTime at={at} />.
        </p>
      );
    }
    return (
      <p
        className={style}
        title="Nothing here orders them against each other. While no citation says which document its § belongs to, most are dated by whichever of dozens of files was touched last."
      >
        {count} whose anchor code last moved at the same moment (<RelativeTime at={at} />).
      </p>
    );
  }
  if (age.state === "older") {
    return (
      <p
        className={style}
        title="This walk cannot see further back, so nothing here says which of them is older than which."
      >
        {count} whose anchor code did not move
        {window === null ? " inside the walk" : ` in the last ${window} commits`}.
      </p>
    );
  }
  if (age.state === "unanchored") {
    return (
      <p
        className={style}
        title="No file this map can read, and no file it cannot read, names the section at all. That is different from having sat still, and it sorts last."
      >
        {count} with nothing to move.
      </p>
    );
  }
  if (age.state === "foreign_only") {
    return (
      <p
        className={style}
        title="A Go sidecar, or a file beside one. Something out there does name the section; the map cannot tell what it does with it, which is not the same as finding the section unclaimed."
      >
        {count} named only by code this map cannot read.
      </p>
    );
  }
  return (
    <p className={style}>
      {count} whose last movement git would not say.
    </p>
  );
}

/**
 * One decision, what the triager said about it, and who said it.
 *
 * The heading and the document slug sit above the sentence the model pulled out, because *line 3
 * of that document* is how the owner refers to a decision. Never a summary.
 *
 * **The reason is text on the row and never a `title`, a tooltip or a disclosure** (§6.2): a
 * triager bug is only fixable if visible without three hundred clicks.
 */
function Line({ pair, children }: { pair: Judged; children?: ReactNode }) {
  const { row, held } = pair;

  return (
    <Inset as="li">
      <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
        <span className="text-xs text-text-muted">{row.section}</span>
        <span className="truncate font-mono text-xs text-text-faint">{row.spec_slug}</span>
        <span className="ml-auto text-xs text-text-faint">
          <RelativeTime at={held.computed_at} />
        </span>
      </div>
      <p className="max-w-prose text-sm text-text">{row.text}</p>
      <p className="max-w-prose text-sm text-text">{held.reason}</p>
      <Whose model={held.model} machineWritten={held.machine_written} />
      {held.checked ? null : (
        <p
          className="text-xs text-text-muted"
          title="Git would not say what the anchor code is, so this neither still stands nor has expired. It is kept because dropping it would read as nobody ever having looked."
        >
          Could not re-check this judgement.
        </p>
      )}
      {children}
    </Inset>
  );
}

/**
 * Who wrote the sentence above it — and the one case where that is not the model.
 *
 * **A reason opening `nucleos:` was written by this daemon**: the record of an answer nobody could
 * parse, flagged rather than dropped. `map_triage.model` names the brain that **answered**, so
 * printing the sentence under that name unqualified would present a machine's failure note as a
 * model's opinion (§6.2's attribution, inverted).
 *
 * **The test lives in the núcleo and is spelled once**, on the payload that can carry the mark
 * (flags only; the silenced pile is always `false`). Do not re-spell `map_triage::DAEMON_MARK` as
 * a TypeScript literal.
 */
function Whose({ model, machineWritten }: { model: string; machineWritten: boolean }) {
  if (machineWritten) {
    return (
      <p
        className="text-xs text-text-muted"
        title={`The ${model} brain answered and nobody could read the answer, so this flag records that. The sentence above is a note about a failure, not an opinion about your code.`}
      >
        Written by NucleOS, not by a model.
      </p>
    );
  }
  return <p className="text-xs text-text-faint">Said by the {model} brain.</p>;
}

/**
 * What a capped list left out.
 *
 * A silent truncation is the defect this feature cures: the rows are cut, the number never is.
 */
function Hidden({ count }: { count: number }) {
  return (
    <p className="text-xs text-text-faint" title="The count above is the whole pile.">
      {count} more not shown.
    </p>
  );
}
