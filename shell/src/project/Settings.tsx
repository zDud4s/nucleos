import { DAEMON_NAME } from "../copy";
import { useId, useState } from "react";
import { isApiRefusal } from "../data/client";
import {
  SHADOW_EVIDENCE_MODE,
  useScoreboard,
  useSetProjectMode,
  type ClassTally,
} from "../data/autopilot";
import { useSetWipLimit } from "../data/projects";
import { useProjects, type AutopilotMode, type ProjectSummary } from "../data/system";
import {
  MODE_MEANING,
  MODE_REFUSAL_PROSE,
  PROMOTION_EARNED,
  promotionBlocker,
  promotionConfirmLabel,
  promotionConsequence,
} from "../lib/mode";
import { projectPathPlaceholder } from "../lib/platform";
import {
  Button,
  ErrorNote,
  Field,
  Inset,
  ModeSwitch,
  Quiet,
  StaleNote,
  Table,
  Td,
  Th,
  Tip,
} from "../ui";
import { OnboardPanel } from "./Onboard";

/**
 * The settings this app is the author of — the ones that live in the database.
 *
 * Config the app owns, offered as a form and not as a text box: the schema is known, so there is
 * no way to set a fourth mode or a negative ceiling. The settings document is the other half and
 * lives in `AutopilotRules`.
 *
 * The classes are evidence, not settings: drawn as facts rather than controls, because nothing in
 * the núcleo lets a person grant a class by hand and a clickable chip would lie about who decides.
 */

export interface SettingsProps {
  projectId: string;
}

export function Settings({ projectId }: SettingsProps) {
  const projects = useProjects();
  const project = projects.data?.find((row) => row.project_id === projectId);

  if (project === undefined) {
    // A roster that refused is not a roster still being read, and must not keep saying it is.
    return projects.isError && projects.data === undefined ? (
      <ErrorNote>
        The {DAEMON_NAME} gave no reply, so this project&rsquo;s settings are unknown.
      </ErrorNote>
    ) : (
      <p className="text-sm text-text-faint">Reading settings…</p>
    );
  }

  /*
    The roster polls, and a poll that failed after a good one leaves these controls drawn from the
    last answer. The mode switch still sends an absolute value, so it stays; the ceiling's stepper
    sends the number on screen plus or minus one, and that number may be old — so it goes, and the
    note says why, which is the app's rule for an action that would act on stale data.
  */
  const stale = projects.isError;

  /*
    Two blocks side by side and the evidence under both. The two cards stretch to one height so
    the row reads as a pair, with the same padding and heading.
  */
  return (
    <div className="flex flex-col gap-3">
      {stale ? <StaleNote dataUpdatedAt={projects.dataUpdatedAt} /> : null}
      <div className="ws-autonomy grid grid-cols-1 items-stretch gap-3 lg:grid-cols-2">
        <ModeChoice project={project} />
        <Ceiling project={project} stale={stale} />
        <div className="lg:col-span-2">
          <Classes projectId={projectId} project={project} />
        </div>
      </div>
    </div>
  );
}

/**
 * A daemon sentence, as a sentence.
 *
 * `lib/mode.ts` strings are lower-case and unpunctuated because the Autopilot page splices them
 * into its own lines; here each stands alone as a paragraph.
 */
function sentence(text: string): string {
  const trimmed = text.trim();
  if (trimmed === "") return trimmed;
  const capital = trimmed.charAt(0).toUpperCase() + trimmed.slice(1);
  return /[.!?…]$/.test(capital) ? capital : `${capital}.`;
}

/**
 * The frame the three blocks share, so they cannot drift into three layouts.
 *
 * `Inset` is the app's one shared box.
 */
function Block({
  label,
  id,
  about,
  children,
}: {
  label: string;
  /** For a control inside that wants the heading as its name. */
  id?: string;
  /** What the block is, said only on hover or focus beside the heading. */
  about?: React.ReactNode;
  children: React.ReactNode;
}) {
  /*
    An `h3`, under the section's `h2`. These were paragraphs, so the one control on the page that
    decides whether a project acts on its own could not be reached by walking the headings.
  */
  const heading = (
    <h3 id={id} className="text-sm font-semibold text-text-muted">
      {label}
    </h3>
  );
  return (
    <Inset>
      {about === undefined ? (
        heading
      ) : (
        <div className="flex items-center gap-1.5">
          {heading}
          <Tip name={`About ${label}`} tip={about} persist />
        </div>
      )}
      {children}
    </Inset>
  );
}

/**
 * The biggest lever on the page, with the one setting that is meant to be earned.
 *
 * `promotable` is the daemon's arithmetic and is never recomputed here — a control that judged on
 * different numbers from the ones `shadow.rs` computes would misreport whether the proof is
 * enough. Nothing is blocked: an unproven offer warns and lets the person go ahead. The blocker
 * sentence comes from `lib/mode.ts` so the Autopilot page says the same thing.
 *
 * **No optimistic draw.** The route answers a 422 for four different missing prerequisites, so
 * a mode drawn ahead of the answer would have to be un-drawn.
 */
function ModeChoice({ project }: { project: ProjectSummary }) {
  const setMode = useSetProjectMode();
  const refused = setMode.isError && isApiRefusal(setMode.error) ? setMode.error : null;
  // Any other failure is the daemon not answering: said as such, never silence.
  const unreachable = setMode.isError && refused === null;
  /**
   * The folder to send with the next change.
   *
   * A project in `off` has no `project_root` in the roster, so the first change may be refused
   * with the bare 422 that asks for one. The field below is where the owner supplies it.
   */
  const [root, setRoot] = useState(project.project_root ?? "");
  // The same reading `Autopilot.tsx` makes: the bare 422 that is not `not_onboarded`.
  const needsRoot = refused !== null && refused.status === 422 && refused.code !== "not_onboarded";
  /** The change that was refused, to be sent again with the folder. */
  const refusedMode = setMode.variables?.mode;
  const withheld = project.withheld_classes_ready ?? 0;
  const blocker = promotionBlocker(project, withheld);
  // Only an explicit verdict counts as enough proof; a row without one warns.
  const proven = project.promotable === true;
  /**
   * Whether the third segment is armed, so this block can say what confirming it would do.
   *
   * The sentence is not the armed label: 52 characters inside a segment wrap, and a control that
   * grows while armed moves the button away from the pointer. It goes under the switch.
   */
  const [armed, setArmed] = useState(false);
  /** The id the armed switch points at, so the sentence is read as the button's description. */
  const consequenceId = useId();
  /**
   * The id of the blocker sentence, for a "Let it act" without enough shadow proof.
   *
   * That segment is live (it warns, it does not refuse); the blocker paragraph below says what is
   * missing. The consequence sentence is for an offer that has the proof.
   */
  const blockerId = useId();

  function change(mode: AutopilotMode, folder?: string) {
    // The folder typed below wins; otherwise the one the daemon already has. A project that is
    // `off` has none in the roster, and then the daemon may answer 422 asking for it.
    const sent = folder ?? project.project_root;
    setMode.mutate({
      project_id: project.project_id,
      mode,
      ...(sent === null || sent.trim() === "" ? {} : { project_root: sent }),
    });
  }

  return (
    <Block label="Mode">
      {/*
        `focusableWhenInert`: pressing a segment makes it the setting, which makes it inert — and
        a native `disabled` would drop the focus that pressed it to `<body>`. The same holds while
        the write is in flight, when all three are inert at once.
      */}
      <ModeSwitch
        value={project.mode}
        proven={proven}
        shortReason={blocker}
        actArmedLabel={promotionConfirmLabel(project)}
        actConsequence={promotionConsequence(project)}
        onArmedChange={setArmed}
        actDescribedBy={proven ? consequenceId : blockerId}
        titles={{
          off: sentence(MODE_MEANING.off),
          shadow: sentence(MODE_MEANING.shadow),
          active: sentence(MODE_MEANING.active),
        }}
        busy={setMode.isPending}
        focusableWhenInert
        fill
        onChoose={(mode) => change(mode)}
      />

      {/* Immediately under the switch and above everything else this block says, so arming
          pushes the standing copy down rather than moving the button itself. In the document
          at rest, hidden, so the switch can be described before it is armed: a description
          attached at the moment of arming lands on a button that already has focus and is
          not re-announced. `.sr-only` is absolutely positioned — nothing moves. */}
      <p className={armed ? "text-xs text-text-muted" : "sr-only"} id={consequenceId}>
        {promotionConsequence(project)}
      </p>

      {/*
        The gate, described but not drawn: the segment points at it, so it is read with the
        control, and the warning an unproven press opens says it on screen when it matters.
      */}
      {project.mode !== "active" ? (
        <p id={blockerId} className="sr-only">
          {sentence(proven ? PROMOTION_EARNED : blocker)}
        </p>
      ) : null}

      {refused !== null ? (
        <ErrorNote>{MODE_REFUSAL_PROSE[refused.code] ?? refused.detail}</ErrorNote>
      ) : null}
      {unreachable ? (
        <ErrorNote>
          Could not reach the {DAEMON_NAME}: this project&rsquo;s setting is unchanged.
        </ErrorNote>
      ) : null}
      {/* The bare 422 asks for a folder, and this is where it is given: a project in `off` has
          none in the roster. Same field and same retry as the Autopilot page. */}
      {needsRoot && refusedMode !== undefined ? (
        <Inset>
          <Field label={`Folder for ${project.project_id}`}>
            <input
              type="text"
              value={root}
              spellCheck={false}
              placeholder={projectPathPlaceholder()}
              onChange={(event) => setRoot(event.target.value)}
            />
          </Field>
          <Button
            variant="ghost"
            disabled={root.trim() === "" || setMode.isPending}
            onClick={() => change(refusedMode, root.trim())}
          >
            Try again with this folder
          </Button>
        </Inset>
      ) : null}
      {/* The one refusal this block can resolve in place: onboard, then choose again. */}
      {refused?.code === "not_onboarded" ? (
        <Inset>
          <OnboardPanel projectId={project.project_id} root={project.project_root ?? ""} />
        </Inset>
      ) : null}
    </Block>
  );
}

/**
 * The open-proposal brake, with what it is holding beside it.
 *
 * **This is not the slot ceiling**, and the two are easy to confuse because both are called a
 * limit: `wip_limit` bounds proposals waiting on a person, and `max_concurrent_slots` bounds
 * worktrees. The Occupancy panel above draws the second.
 *
 * The count beside it matters: a ceiling of three reads as slack until you know two are taken.
 * `queue_full` is the daemon's own verdict (`queue_is_full` compares `open >= limit`); never
 * reimplement it here.
 */
function Ceiling({ project, stale }: { project: ProjectSummary; stale: boolean }) {
  const setLimit = useSetWipLimit();
  const limit = project.wip_limit;
  const open = project.open_review_items;
  const headingId = useId();
  const readingId = useId();
  const busy = setLimit.isPending;
  const refused = setLimit.isError && isApiRefusal(setLimit.error) ? setLimit.error : null;

  function set(next: number | null) {
    setLimit.mutate({ projectId: project.project_id, limit: next });
  }

  /*
    `null` is the brake OFF and is not a ceiling of zero: the daemon compares
    `open >= limit`, so zero would mean "never start anything again" — the opposite end of
    the same axis.

    The word "off" and deliberately NOT an em dash. The dash is this page's mark for a
    reading nobody took, and it is on the screen four times already; a brake somebody chose
    to switch off is the opposite of an absent measurement, and one glyph meaning both
    would be the collapse the rest of the page is built to avoid.
  */
  const figure = (
    <span className="min-w-10 text-center text-sm font-semibold tabular-nums text-text">
      {limit === null ? "off" : limit}
    </span>
  );

  /*
    Polite and live, because this is what a press on the stepper changes and the stepper
    itself says nothing: "Raise the ceiling" is the same label before and after. It is also
    each step's description, so a step that cannot be pressed — lower at zero, "no ceiling"
    when there is none — is read beside the reason.
  */
  const reading = (
    <p id={readingId} aria-live="polite" className="text-base font-medium tabular-nums text-text">
      {limit === null
        ? `no ceiling: ${open} ${open === 1 ? "proposal" : "proposals"} waiting on you`
        : `${open} of ${limit} taken`}
    </p>
  );

  /*
    The same reading as a gauge, one cell per place under the ceiling, so "3 of 4" is seen before
    it is read. Decorative: the sentence above is what a screen reader hears. Past a dozen places
    the cells would be slivers, so it becomes one continuous bar.
  */
  const taken = limit === null ? 0 : Math.min(open, limit);
  const meter =
    limit === null || limit === 0 ? null : (
      <div
        aria-hidden="true"
        className="flex w-full gap-1"
        title={project.queue_full ? "Holding new work" : undefined}
      >
        {limit <= 12 ? (
          Array.from({ length: limit }, (_, i) => (
            <span
              key={i}
              className={`h-1.5 flex-1 rounded-full ${i < taken ? (project.queue_full ? "bg-tone-paused-fg" : "bg-tone-active-fg") : "bg-surface-sunken"}`}
            />
          ))
        ) : (
          <span className="h-1.5 flex-1 overflow-hidden rounded-full bg-surface-sunken">
            <span
              className={`block h-full rounded-full ${project.queue_full ? "bg-tone-paused-fg" : "bg-tone-active-fg"}`}
              style={{ width: `${(taken / limit) * 100}%` }}
            />
          </span>
        )}
      </div>
    );

  return (
    <Block
      label="Open-proposal ceiling"
      id={headingId}
      about={
        project.queue_full
          ? "How many proposals may wait on you before new work here is held. The ceiling is reached, so new work is being held."
          : "How many proposals may wait on you before new work here is held."
      }
    >
      {/* The reading and the stepper share one line, the stepper at the right edge; the gauge
          sits under both, inside the card's padding. */}
      <div className="flex flex-wrap items-center justify-between gap-2">
        {reading}
        {stale ? null : (
          <div
            role="group"
            aria-labelledby={headingId}
            aria-busy={busy}
            className="flex items-center gap-1"
          >
            <span className="inline-flex items-center rounded-md border border-border-strong">
              <Step
                label="Lower the ceiling"
                inert={limit === null || limit <= 0 || busy}
                describedBy={readingId}
                onPress={() => set(limit === null ? null : limit - 1)}
              >
                −
              </Step>
              {figure}
              <Step
                label="Raise the ceiling"
                inert={busy}
                describedBy={readingId}
                onPress={() => set(limit === null ? 1 : limit + 1)}
              >
                +
              </Step>
            </span>
            {/* Unsetting the ceiling, as a small icon rather than a standalone button. */}
            <Step
              label="No ceiling"
              title="No ceiling"
              inert={limit === null || busy}
              describedBy={readingId}
              onPress={() => set(null)}
            >
              ×
            </Step>
          </div>
        )}
      </div>
      {meter}

      {/* A failed write used to say nothing, so the number on screen was the only answer — and it
          was the old number, looking like a change that had not landed yet. */}
      {setLimit.isError ? (
        <ErrorNote>
          {refused === null
            ? `The ceiling was not changed: the ${DAEMON_NAME} gave no reply.`
            : `The ceiling was not changed: ${refused.detail}`}
        </ErrorNote>
      ) : null}
    </Block>
  );
}

/**
 * One step of the ceiling, inert in the house way: `aria-disabled` and a press that does nothing.
 *
 * Not native `disabled`: the press that lowers the ceiling to zero is the press that disables
 * "lower", and the focus would fall to `<body>`. Kept focusable, a step is described by the
 * reading beside it, which is the reason it cannot be pressed.
 */
function Step({
  label,
  title,
  inert,
  describedBy,
  onPress,
  children,
}: {
  label?: string;
  title?: string;
  inert: boolean;
  describedBy: string;
  onPress: () => void;
  children: React.ReactNode;
}) {
  return (
    <button
      type="button"
      aria-label={label}
      title={title}
      aria-disabled={inert ? "true" : undefined}
      aria-describedby={describedBy}
      onClick={() => {
        if (!inert) onPress();
      }}
      className={`${label === undefined ? "min-h-[1.875rem] rounded-md border border-border-strong px-3 text-sm hover:border-text-faint aria-disabled:hover:border-border-strong" : "h-[1.875rem] w-8 rounded-md text-base hover:bg-surface-sunken hover:text-text aria-disabled:hover:bg-transparent"} text-text-muted aria-disabled:cursor-not-allowed aria-disabled:opacity-(--opacity-disabled)`}
    >
      {children}
    </button>
  );
}

/**
 * What the classifier has been judged on, class by class.
 *
 * Facts, not controls: **no per-chip verdict is computed here.** The bar counts reviews and
 * agreements distinct by `(tool_name, tool_input)` while this tally counts every row, so a local
 * verdict would disagree with the rule that gates promotion. The aggregate is the daemon's.
 *
 * `shadow` rows only: a `worktree`-mode decision was enforced, not recorded, so it is not
 * evidence (`shadow_readiness` reads the same `WHERE`).
 */
function Classes({ projectId, project }: { projectId: string; project: ProjectSummary }) {
  const scoreboard = useScoreboard(projectId);
  const rows = (scoreboard.data ?? []).filter((row) => row.mode === SHADOW_EVIDENCE_MODE);

  return (
    <Block
      label="Action classes"
      about="The bar counts each distinct command once; the table counts every decision, so its numbers run higher than the bar's."
    >
      {scoreboard.data === undefined ? (
        scoreboard.isError ? (
          <ErrorNote>The {DAEMON_NAME} did not say what the classifier has been judged on here.</ErrorNote>
        ) : (
          <p className="text-xs text-text-faint">Reading…</p>
        )
      ) : rows.length === 0 ? (
        /*
          Nothing recorded is not "zero of zero clear". A project that has never run in shadow has
          taken no measurement, and saying it failed one would be inventing a result.
        */
        <Quiet says="Nothing recorded in shadow yet.">
          There is no measurement here, which is not the same as a bad one.
        </Quiet>
      ) : (
        <>
          {/*
            One verdict, and it comes first: the daemon's count, which is the one that gates the
            third mode. The table under it is the volume of evidence, not a second verdict.

            It used to be the other way round — a row of pills reading `read-local 18/46` above a
            sentence saying all five cleared the bar. A fraction at 39% beside "clears the bar"
            reads as a contradiction, on the panel where somebody decides whether to let go of
            the wheel; the fraction was reviewed-of-decided, and it said so only on hover.
          */}
          <p className="text-sm text-text">
            {project.classes_ready} of {project.classes_total}{" "}
            {project.classes_total === 1 ? "class clears" : "classes clear"} the bar.
          </p>
          {/* Full width: the card is the measure, and a narrower table left half of it empty. */}
          <div className="w-full">
            <Table label="Shadow decisions by action class">
              <thead>
                <tr>
                  <Th>Class</Th>
                  <Th num>Decided</Th>
                  <Th num>Reviewed</Th>
                  <Th num>Disagreed</Th>
                </tr>
              </thead>
              <tbody>
                {rows.map((row) => (
                  <ClassRow key={row.action_class} row={row} />
                ))}
              </tbody>
            </Table>
          </div>
        </>
      )}
      {scoreboard.isError && scoreboard.data !== undefined ? (
        <StaleNote dataUpdatedAt={scoreboard.dataUpdatedAt} />
      ) : null}
    </Block>
  );
}

/**
 * One class and its three tallies, each in a column that says what it counts.
 *
 * The class name is the daemon's identifier, set in mono (the Three Faces Rule); numbers are
 * tabular. No pill: these are facts rather than states.
 */
function ClassRow({ row }: { row: ClassTally }) {
  return (
    <tr>
      {/* A row header, which `Table` dresses as a column head (capitals, faint); the identifier
          is the daemon's own spelling and is set back to it. */}
      <Th scope="row">
        <span className="font-mono text-sm font-normal tracking-normal text-text normal-case">
          {row.action_class}
        </span>
      </Th>
      <Td num muted>
        {row.total}
      </Td>
      <Td num muted>
        {row.reviewed}
      </Td>
      <Td num muted>
        {row.disagree}
      </Td>
    </tr>
  );
}
