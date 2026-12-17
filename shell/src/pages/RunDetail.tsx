import { memo, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { Link, useNavigate, useParams, useSearch } from "@tanstack/react-router";
import { DAEMON_NAME } from "../copy";
import { isApiRefusal, type ApiRefusal } from "../data/client";
import { routeTriple } from "../data/route";
import {
  RECORDED,
  runIsAlive,
  useCancelRun,
  useEndTurns,
  useReleaseWorktree,
  useRun,
  useRunBriefing,
  useRunStop,
  useRunTail,
  useSteerRun,
  type BriefingItem,
  type RunDetail as Run,
  type RunTailChunk,
  type StopDecision,
} from "../data/runs";
import {
  Badge,
  Button,
  ConfirmButton,
  ContextMeter,
  CostLine,
  ErrorNote,
  PageHeader,
  Panel,
  Quiet,
  RefusalNote,
  RunPipeline,
  partOfText,
  Section,
  Skeleton,
  StateView,
  Tip,
  useDelayedLoading,
  usePaletteGroup,
} from "../ui";
import { usePageKeys } from "../project/pageKeys";
import { JudgeOpinionsBlock } from "./AutopilotJudge";
import { readRunStream, type RunEvent } from "../lib/run-stream";
import "./runs.css";
import "./run-diff.css";
import { useRunDiff, useRunDiffFile, type RunDiffFile } from "../data/useRunDiff";
import { plural, pluralWord } from "../lib/plural";

/**
 * One run, in full.
 *
 * Four blocks, in the order a person reads them: what this run is, what the
 * gate said about it, what it is writing right now, and what it wrote in the
 * end. The composer is fifth and only exists for a run that opted in.
 *
 * Nothing on this page renders the run's output as markup. Every stream here is
 * text a model wrote, and text a model wrote is untrusted input — there is no
 * `dangerouslySetInnerHTML` on this page and there must never be one.
 */
/** The sections of a run `?tab=` may name. */
export const RUN_TAB_VALUES: readonly string[] = ["gate", "steps", "output", "diff"];

/** `?tab=` on a run: one of {@link RUN_TAB_VALUES}; anything else is dropped. */
export function validateRunSearch(search: Record<string, unknown>): { tab?: string } {
  const raw = search.tab;
  return typeof raw === "string" && RUN_TAB_VALUES.includes(raw) ? { tab: raw } : {};
}

/**
 * What each `?tab=` value looks for on the page, by the label a section carries. There are no real
 * tabs here: `tab` picks a section, which is scrolled into view and focused. `diff` is the hook for
 * the Diff section another branch adds; until a section with that label exists, it does nothing.
 */
export const TAB_SECTIONS: Readonly<Record<string, string>> = {
  gate: "Test gate",
  steps: "Why it stopped",
  output: "Live output",
  diff: "Diff",
};

/** The element a section label names: a `<section aria-label>`, or the section under a matching heading. */
export function findRunSection(label: string, root: ParentNode = document): HTMLElement | null {
  for (const s of Array.from(root.querySelectorAll<HTMLElement>("section[aria-label]"))) {
    if (s.getAttribute("aria-label") === label) return s;
  }
  for (const h of Array.from(root.querySelectorAll<HTMLElement>("h2, h3"))) {
    if (h.textContent?.trim() === label) return h.closest<HTMLElement>("section") ?? h;
  }
  return null;
}

/**
 * Scroll to and focus the section `tab` names once it is on the page. Sections such as "Why it
 * stopped" render after their own fetch, so while the target is missing the DOM is watched (for at
 * most a few seconds) rather than looked at once.
 */
function useRunTabFocus(tab: string | undefined, ready: boolean) {
  useEffect(() => {
    if (!ready || tab === undefined) return;
    const label = TAB_SECTIONS[tab];
    if (label === undefined) return;
    const go = (): boolean => {
      const el = findRunSection(label);
      if (el === null) return false;
      el.tabIndex = -1;
      const calm =
        typeof window.matchMedia === "function" && window.matchMedia("(prefers-reduced-motion: reduce)").matches;
      el.scrollIntoView?.({ behavior: calm ? "auto" : "smooth", block: "start" });
      el.focus({ preventScroll: true });
      return true;
    };
    if (go()) return;
    const watcher = new MutationObserver(() => {
      if (go()) watcher.disconnect();
    });
    watcher.observe(document.body, { childList: true, subtree: true });
    const giveUp = setTimeout(() => watcher.disconnect(), 5000);
    return () => {
      watcher.disconnect();
      clearTimeout(giveUp);
    };
  }, [tab, ready]);
}

export function RunDetail() {
  const params = useParams({ strict: false }) as { runId?: string };
  const id = Number(params.runId);
  const valid = Number.isSafeInteger(id) && id > 0;

  if (!valid) return <UnknownRun raw={params.runId} />;
  return <KnownRun id={id} />;
}

/**
 * The way back to the index, above the title.
 *
 * One crumb, at the top, where a person looks when they realise they are in the
 * wrong run.
 */
function Crumb() {
  return (
    <p className="runs-crumb">
      <Link to="/runs">Runs</Link>
    </p>
  );
}

function UnknownRun({ raw }: { raw: string | undefined }) {
  return (
    <>
      <Crumb />
      <PageHeader title="Run" />
      <ErrorNote>
        <code>{raw ?? "(nothing)"}</code> is not a run id: runs are numbered.
      </ErrorNote>
    </>
  );
}

function KnownRun({ id }: { id: number }) {
  const run = useRun(id);
  const cancel = useCancelRun();
  const release = useReleaseWorktree(id);
  const detail = run.data;
  const showSkeleton = useDelayedLoading(detail === undefined && !run.isError);
  // The way out of a run, by key. Cancelling is deliberately not offered here: it is the
  // hold-to-confirm button in the header, and a palette row or a bare key must not stop a run.
  const navigate = useNavigate();
  const toRuns = () => void navigate({ to: "/runs" });
  const toSessions = () => void navigate({ to: "/operation", search: { layer: "agents" } });
  usePaletteGroup({
    id: "run-detail-actions",
    heading: "This run",
    items: [
      { id: "run-detail-all", label: "All runs", match: "all runs back list", shortcut: "B", run: toRuns },
      { id: "run-detail-fleet", label: "Open agent sessions", match: "open agent sessions fleet", shortcut: "F", run: toSessions },
    ],
  });
  usePageKeys({ b: toRuns, f: toSessions });
  const search = useSearch({ strict: false }) as Record<string, unknown>;
  useRunTabFocus(validateRunSearch(search).tab, detail !== undefined);

  if (detail === undefined) {
    return (
      <>
        <Crumb />
        <PageHeader title={`Run ${id}`} />
        {run.isError ? (
          <DetailError error={run.error} onRetry={() => void run.refetch()} />
        ) : showSkeleton ? (
          <Skeleton label={`Loading run ${id}`} variant="cards" count={3} />
        ) : null}
      </>
    );
  }

  const alive = runIsAlive(detail.status);

  /*
    Keyed, and in an array, because the order changes with `alive` and `RunTail` holds
    the text it has accumulated in state. Reordered as bare JSX, React would reconcile
    by position: the moment a run ended, the tail would unmount and everything a person
    was reading would be replaced by "recorded — this run has no live tail". With keys
    it moves and keeps what it has.
  */
  const blocks = [
    <FactsPanel key="facts" run={detail} />,
    /* One panel for both answers to "how did this end": what the suite said, then why the
       run stopped. Before the output, which is the order a person reads them in. */
    <EndBlock key="end" run={detail} id={id} alive={alive} />,
    <RunTail key="tail" id={id} alive={alive} recorded={detail.stdout} />,
    <BriefingBlock key="briefing" id={id} />,
    <StdStreams key="streams" run={detail} />,
    /* Last, not beside EndBlock: the live-run reorder below lifts block 2 by position. */
    <JudgeOpinionsBlock key="judge" runId={id} />,
  ];
  /* While the run is going, what it is writing right now is the only block on this page
     that is changing, and it was fourth. A live run is watched, not read. */
  if (alive) blocks.unshift(...blocks.splice(2, 1));

  return (
    <>
      <Crumb />
      <PageHeader
        title={`Run ${id}`}
        headline={headline(detail)}
        actions={
          <div className="runs-detail-actions">
            {alive && (
              <ConfirmButton
                label="Cancel run"
                confirmLabel="Cancel it now"
                variant="ghost"
                intent="stop"
                onConfirm={() => cancel.mutate(id)}
              />
            )}
            {/* A worktree is only ever released from the pause: at any other
                moment the tree is still being worked in, and the daemon says so
                with a 409 rather than taking the work with it. */}
            {detail.status === "awaiting_approval" && (
              <ConfirmButton
                label="Release worktree"
                confirmLabel="Give the tree back"
                variant="quiet"
                onConfirm={() => release.mutate()}
              />
            )}
          </div>
        }
      />

      {cancel.isError && <MutationNote error={cancel.error} what="that run could not be cancelled" />}
      {release.isError && <MutationNote error={release.error} what="that worktree could not be released" />}

      {/* The shape first, then the figures. Which stage a run is standing at is what somebody
          opens the page to see, and it was previously assembled by reading a badge here, a
          second badge beside it and an exit code four blocks down. */}
      <PartOfLine partOf={detail.part_of} />
      <section className="runs-overview" aria-label="Overview">
        <RunPipeline
          run={detail}
          alive={alive}
          onOpenRun={(runId) =>
            void navigate({ to: "/runs/$runId", params: { runId: String(runId) } })
          }
        />
        <div className="runs-overview-readings">
          <Outcome run={detail} />
          <Instruments run={detail} />
        </div>
      </section>

      <div className="runs-blocks">
      {blocks}

      {/* Absent, not disabled. `steerable` was decided when the run was created
          and cannot change, so nothing a person could do here would make this
          run listen — a greyed-out box would be an invitation to try. */}
      {detail.steerable && <SteeringBox id={id} running={detail.status === "running"} />}
      </div>
    </>
  );
}

/**
 * What this run's chain belongs to, as plain text: a tree node or a job. Not a link, because the
 * shell has no route for a tree or a job to send it to.
 */
function PartOfLine({ partOf }: { partOf: Run["part_of"] }) {
  const text = partOfText(partOf);
  return text === null ? null : <Quiet compact says={text} />;
}

/* --------------------------------------------------------------- outcome -- */

/**
 * The run's exit code, said once, and where it went next.
 *
 * This strip is the one place for the run's exit code and for the two links that
 * matter most once a run is over: the run that continued it and the conversation it
 * belongs to. The gate's exit code stays in the test gate panel because it is a
 * different number, the suite's and not the run's. Absent is not zero: a run killed
 * before it reported has no exit code, which is not the same as exiting 0.
 */
function Outcome({ run }: { run: Run }) {
  return (
    <section className="runs-outcome" aria-label="Outcome">
      <span className="runs-outcome-exit" title="How the run process ended">
        {run.exit_code === null ? "No exit code recorded" : `Exit code ${run.exit_code}`}
      </span>
      {run.successor_run_id !== null && (
        <span className="runs-outcome-link" title="This run handed its context on">
          <Link to={`/runs/${run.successor_run_id}`}>Run {run.successor_run_id} continued it</Link>
        </span>
      )}
      {run.chat_id != null && (
        <span className="runs-outcome-link" title="This run is one turn of a conversation">
          <Link to={`/chats/${run.chat_id}`}>See the conversation</Link>
        </span>
      )}
    </section>
  );
}

/* ----------------------------------------------------------- instruments -- */

/**
 * The two readings that are figures, on one line under the pipeline.
 *
 * No state badges here: `RunPipeline` above draws the run's and the gate's state as
 * stages, and two readings of one state are a poll apart, so they would disagree.
 * The states are the picture's; the figures are this row's.
 *
 * Figures are drawn as themselves, not as prose, so they can be compared with the
 * run before: what has it cost, and how full is it.
 */
function Instruments({ run }: { run: Run }) {
  return (
    <div className="runs-instruments">
      <div className="runs-gate-line">
        <CostLine
          costUsd={run.cost_usd}
          inputTokens={run.input_tokens}
          outputTokens={run.output_tokens}
          cachedTokens={run.cache_read_tokens}
        />
        {/* A bar needs a width to be a bar. It takes the slack rather than a fixed
            column, so on a wide window it is a readable gauge and on a narrow one it
            wraps whole instead of collapsing to a dash. */}
        <div className="min-w-[14rem] flex-1">
          <ContextMeter fill={run.context_fill} />
        </div>
      </div>
    </div>
  );
}

/* ---------------------------------------------------------------- facts -- */

function FactsPanel({ run }: { run: Run }) {
  const route = routeInfo(run);
  return (
    <Panel title="Details">
      {/* Status, cost and context fill are the overview above. What is left is a definition
          list read once: what the run is, how it was routed, what went into its prompt. */}
      <dl className="runs-kv">
        <Fact label="Project">{run.project_id ?? "no project"}</Fact>
        <Fact label="Session">{run.session_id ?? "none recorded"}</Fact>
        <Fact label="Turns">{run.num_turns === null ? "none recorded" : String(run.num_turns)}</Fact>
        <Fact label="Steerable">{run.steerable ? "yes" : "no"}</Fact>
        <RouteRows route={route} />
        <Fact
          label="Prompt"
          hint={
            run.authored_prompt_estimate === null ? undefined : (
              <Tip
                name="About this estimate"
                tip={
                  run.cli_own_estimate === null
                    ? "This run reported no token usage, so there is nothing to subtract our share from."
                    : "Tool schemas, standing instructions, helpers and the prompt, against everything else the CLI sent: undivided, because nothing here can tell its parts apart."
                }
              />
            )
          }
        >
          <PromptBudget authored={run.authored_prompt_estimate} cliOwn={run.cli_own_estimate} />
        </Fact>
      </dl>
      <RouteNotes route={route} />
    </Panel>
  );
}

/** The `route_failed` JSON array as `a, b`; null when absent, empty or unreadable. */
function failedAttempts(raw: string | null | undefined): string | null {
  if (typeof raw !== "string" || raw === "") return null;
  try {
    const parsed: unknown = JSON.parse(raw);
    if (!Array.isArray(parsed)) return null;
    const labels = parsed.filter((label): label is string => typeof label === "string" && label !== "");
    return labels.length === 0 ? null : labels.join(", ");
  } catch {
    return null;
  }
}

/**
 * What ran, and what the local router would have had it run.
 *
 * Renders nothing when the run carries none of it — a run from before the
 * router has no trail, and an empty section would claim there was one.
 * In `shadow` the advice is only a comparison, so it says whether it matched;
 * in `apply` the advice is what ran, and no comparison is drawn.
 */
interface RouteInfo {
  ran: string | null;
  advised: string | null;
  mode: "shadow" | "apply" | null;
  failed: string | null;
  unadvised: boolean;
  matched: boolean;
}

function routeInfo(run: Run): RouteInfo {
  const ran = routeTriple([run.runner, run.model, run.effort]);
  const advised = routeTriple([run.advised_runner, run.advised_model, run.advised_effort]);
  const mode = run.route_mode === "shadow" || run.route_mode === "apply" ? run.route_mode : null;
  const failed = failedAttempts(run.route_failed);
  // A mode with no decision is the router having given nothing usable: down, slow, refused, or an
  // answer outside what was asked. The run launched as it would have without it.
  const unadvised = mode !== null && !run.route_decision_id && advised === null;
  const matched =
    mode === "shadow" &&
    advised !== null &&
    run.advised_runner === run.runner &&
    run.advised_model === run.model &&
    run.advised_effort === run.effort;
  return { ran, advised, mode, failed, unadvised, matched };
}

/**
 * What ran, and what the local router would have had it run, as rows of the details list.
 * Nothing when the run carries none of it: a run from before the router has no trail.
 * In `shadow` the advice is only a comparison, so it says whether it matched.
 */
function RouteRows({ route }: { route: RouteInfo }) {
  const { ran, advised, mode, matched } = route;
  return (
    <>
      {ran !== null && <Fact label="Ran with">{ran}</Fact>}
      {mode !== null && advised !== null && (
        <Fact label="Router advised">
          {advised} <Badge tone={mode === "apply" ? "active" : "shadow"}>{mode}</Badge>
          {mode === "shadow" && (
            <span
              className="runs-route-match"
              title={matched ? "Matches what ran" : "Differs from what ran"}
            >
              {matched ? "matches" : "differs"}
            </span>
          )}
        </Fact>
      )}
    </>
  );
}

function RouteNotes({ route }: { route: RouteInfo }) {
  const { unadvised, failed } = route;
  if (!unadvised && failed === null) return null;
  return (
    <div className="runs-kv-notes">
      {unadvised && <p title="No usable advice; ran as configured">No advice</p>}
      {failed !== null && <p title="Already failed on this item">{`Failed before: ${failed}`}</p>}
    </div>
  );
}

/**
 * Where this run's prompt came from: the part we wrote, and everything else.
 *
 * **Two numbers, and there will never be a third.** The daemon knows exactly
 * what it put on the command line and the total the CLI reported, but not how
 * the remainder divides (the CLI's own system prompt, built-in tool definitions,
 * anything it loaded from a CLAUDE.md). A third line naming one of them would be
 * a guess wearing a measurement's clothes.
 *
 * Both are labelled *estimate* and neither is labelled *tokens*, because both
 * are four characters to the token — right about the order of magnitude and
 * wrong by tens of percent about anything finer.
 *
 * Absent is not zero, twice over. A run this daemon did not build a command
 * line for recorded nothing, and says so; a run that recorded what it wrote but
 * reported no usage has nothing to subtract from, so it shows what we wrote and
 * says the rest is unknown rather than showing a residual of zero — which would
 * read as *the CLI added nothing*, the exact opposite of the truth.
 */
function PromptBudget({ authored, cliOwn }: { authored: number | null; cliOwn: number | null }) {
  // Grouped by a NAMED locale rather than the host's: a bare `toLocaleString()`
  // follows the machine's ICU locale (e.g. `10 500` with a narrow no-break space).
  // The shell is English throughout.
  const grouped = (value: number) => value.toLocaleString("en-US");
  if (authored === null) {
    return (
      <p className="runs-kv-quiet" title="This run did not record what went into its prompt">
        Prompt not recorded
      </p>
    );
  }
  return (
    <>
      <p className="ui-cost">
        {/* One template literal rather than an interpolation between two text
            nodes: React would render three children, and a reading split across
            three nodes is one no test — and no screen reader — can match as the
            sentence it is. */}
        <span className="ui-cost-money">{`≈ ${grouped(authored)} estimate: what we wrote`}</span>
        <span className="ui-cost-tokens">
          {cliOwn === null ? "the rest is unknown" : `≈ ${grouped(cliOwn)} estimate: the CLI's own`}
        </span>
      </p>
    </>
  );
}

function Fact({
  label,
  hint,
  children,
}: {
  label: string;
  /** The info mark for this row, drawn right after the label (DESIGN.md, info icon placement). */
  hint?: ReactNode;
  children: ReactNode;
}) {
  return (
    <div className="runs-fact">
      <dt>
        {label}
        {hint}
      </dt>
      <dd>{children}</dd>
    </div>
  );
}

/* ------------------------------------------------------- how it ended -- */

/**
 * The two answers to "how did this end" in one panel, the suite's and the tool gate's.
 *
 * The sub-headings keep the distinction the two names exist for: "Test gate" is a
 * deterministic suite, "Why it stopped" is the daemon's own account. The second is
 * silent while it loads or when it cannot be read, so the panel then holds the first alone.
 */
function EndBlock({ run, id, alive }: { run: Run; id: number; alive: boolean }) {
  return (
    <Panel title="How it ended">
      <div className="runs-end">
        <GateSection run={run} />
        <StopSection id={id} alive={alive} />
        <DiffSection run={run} />
      </div>
    </Panel>
  );
}

/* ----------------------------------------------------------------- gate -- */

/**
 * What the gate said — three outcomes out of three, and a fourth for *nobody
 * asked*.
 *
 * A NULL `gate_status` is **no gate configured**, and it is rendered through
 * the same table every other state on this page goes through, so it cannot
 * quietly become a red pill: an absent test suite is not a failure.
 */
function GateSection({ run }: { run: Run }) {
  const measured = run.gate_status !== null && run.gate_status.trim() !== "";
  return (
    <Section label="Test gate" level={3}>
      {/* The VERDICT is the second instrument in the strip above — it is a reading, and a
          reading belongs where the other three are. What stays here is the evidence
          behind it, which is not a badge: the exit code, the sentence for a run nothing
          measured, and whatever the suite printed. */}
      {measured && (
        <p className="runs-gate-line">
          <span className="runs-gate-exit">
            {run.gate_exit_code === null ? "no gate exit code recorded" : `Test gate exit ${run.gate_exit_code}`}
          </span>
        </p>
      )}
      {!measured && (
        <p className="runs-gate-note" title="Nothing measured: no gate configured">
          No gate
        </p>
      )}
      {run.gate_output !== null && run.gate_output !== "" && (
        <pre className="runs-pre">{run.gate_output}</pre>
      )}
    </Section>
  );
}

/* --------------------------------------------------------- why it stopped -- */

/**
 * Why the run stopped, which is a different question from the one the panel
 * above answers.
 *
 * **The two titles carry the whole distinction and neither may say just "gate".**
 * "Test gate" above is the DETERMINISTIC gate: a test suite that ran and returned an
 * exit code, a verdict about the code. This is the TOOL gate: the classifier
 * deciding, call by call, whether the run was allowed to do a thing — and its
 * `kind: "gate"` means the run stopped waiting for a person to say yes.
 *
 * Nothing is rendered from `leading_up` for a kind that does not carry it: the
 * daemon sends `null` there rather than omitting the key, so an empty list and
 * "not applicable" stay distinguishable.
 */
function StopSection({ id, alive }: { id: number; alive: boolean }) {
  const { data, isError } = useRunStop(id, alive);

  // Silent while it has not arrived and silent if it fails. This block is an
  // explanation of something already visible above, so a spinner or an error
  // strip here would be a second failure report about a page that is fine.
  if (isError || !data) return null;

  return (
    <Section label="Why it stopped" level={3}>
      <p className="runs-gate-line">{data.summary}</p>

      {/* §5.3. An empty list is the same shape whether the mode records nothing
          or the run simply asked for nothing, and only one of those is worth a
          person's time. */}
      {!data.decisions_recorded && (
        <p className="runs-gate-note" title="Watched by its starter: no tool gate decisions recorded">
          No gate decisions
        </p>
      )}

      {data.timeout !== null && (
        <p className="runs-gate-note">
          {`Ran ${minutes(data.timeout.elapsed_seconds)}, silence ceiling ${minutes(
            data.timeout.silence_ceiling_seconds,
          )}, wall clock ${minutes(data.timeout.wall_ceiling_seconds)}`}
          {data.timeout.verdict === "silence" ? (
            <span> · went quiet</span>
          ) : (
            <span title="Which limit fired is unknown"> · limit unknown</span>
          )}
        </p>
      )}

      {data.gate !== null && <StopDecisionLine decision={data.gate} highlight />}

      {data.stderr_tail !== null && data.stderr_tail !== "" && (
        <pre className="runs-pre">{data.stderr_tail}</pre>
      )}

      {data.leading_up !== null && data.leading_up.length > 0 && (
        <>
          <p className="runs-gate-note" title="Most recent first">Just before</p>
          {data.leading_up.map((decision, index) => (
            <StopDecisionLine key={`${decision.created_at}-${index}`} decision={decision} />
          ))}
        </>
      )}
    </Section>
  );
}

/* ----------------------------------------------------------------- diff -- */

/**
 * What the run changed: a list of files beside one read-only diff.
 *
 * Choosing a file REPLACES the diff shown. Nothing here expands: no disclosure, no `<details>`, no
 * `aria-expanded`. The file's text is only asked for once it is the selected one.
 */
function DiffSection({ run }: { run: Run }) {
  const alive = runIsAlive(run.status);
  const list = useRunDiff(run.id, alive);
  const files = list.data?.files ?? [];
  const [picked, setPicked] = useState<string | null>(null);
  const selected = files.find((f) => f.path === picked)?.path ?? files[0]?.path ?? null;
  const file = useRunDiffFile(run.id, selected, alive);
  const buttons = useRef<Map<string, HTMLButtonElement>>(new Map());

  const move = (event: React.KeyboardEvent, from: number) => {
    const to = event.key === "ArrowDown" ? from + 1 : event.key === "ArrowUp" ? from - 1 : from;
    if (to === from || to < 0 || to >= files.length) return;
    event.preventDefault();
    const next = files[to].path;
    setPicked(next);
    buttons.current.get(next)?.focus();
  };

  return (
    <Section label="Diff" level={3}>
      {list.isError ? (
        <>
          <ErrorNote onRetry={() => void list.refetch()}>Couldn&apos;t load the diff</ErrorNote>
          <p className="runs-gate-note">Couldn&apos;t load the diff</p>
        </>
      ) : list.data === undefined ? null : files.length === 0 ? (
        <p className="runs-gate-note">No changes</p>
      ) : (
        <>
          <div className="runs-diff">
            <ul className="runs-diff-files" aria-label="Changed files" onKeyDown={(e) => {
              const at = files.findIndex((f) => f.path === selected);
              move(e, at);
            }}>
              {files.map((f) => (
                <li key={f.path}>
                  <DiffFileRow
                    file={f}
                    current={f.path === selected}
                    onPick={() => setPicked(f.path)}
                    register={(el) => {
                      if (el === null) buttons.current.delete(f.path);
                      else buttons.current.set(f.path, el);
                    }}
                  />
                </li>
              ))}
            </ul>
            <div>
              {file.isError ? (
                <>
                  <ErrorNote onRetry={() => void file.refetch()}>Couldn&apos;t load the diff</ErrorNote>
                  <p className="runs-diff-note">Couldn&apos;t load the diff</p>
                </>
              ) : file.data === undefined ? null : (
                <>
                  <pre className="runs-diff-block" tabIndex={0} aria-label={`Diff of ${selected ?? ""}`}>
                    {file.data.text.split("\n").map((line, at) => (
                      <span key={at} className={`runs-diff-line ${diffLineClass(line)}`}>
                        {line === "" ? " " : line}
                      </span>
                    ))}
                  </pre>
                  {file.data.truncated && <p className="runs-diff-note">Truncated at 256 KB</p>}
                </>
              )}
            </div>
          </div>
          {list.data.truncated && <p className="runs-diff-note">Showing first 200 files</p>}
        </>
      )}
    </Section>
  );
}

function DiffFileRow({
  file,
  current,
  onPick,
  register,
}: {
  file: RunDiffFile;
  current: boolean;
  onPick: () => void;
  register: (el: HTMLButtonElement | null) => void;
}) {
  return (
    <button
      type="button"
      ref={register}
      className="runs-diff-file"
      aria-current={current ? "true" : undefined}
      tabIndex={current ? 0 : -1}
      onClick={onPick}
    >
      <span className="runs-diff-path">{file.path}</span>
      <span className="runs-diff-add">{`+${file.added}`}</span>
      <span className="runs-diff-del">{`−${file.removed}`}</span>
      {file.status !== "modified" && <span className="runs-diff-status">{file.status}</span>}
    </button>
  );
}

/** The tint a unified-diff line gets; file headers (`+++`/`---`) stay neutral. */
function diffLineClass(line: string): string {
  if (line.startsWith("@@")) return "runs-diff-line-hunk";
  if (line.startsWith("+++") || line.startsWith("---")) return "";
  if (line.startsWith("+")) return "runs-diff-line-add";
  if (line.startsWith("-")) return "runs-diff-line-del";
  return "";
}

function BriefingBlock({ id }: { id: number }) {
  const { data, isError } = useRunBriefing(id);

  // Like the stop explanation, this is silent while loading or unreadable: it
  // explains a run that is already visible and must not become a second error.
  if (isError || !data || typeof data.traced !== "boolean") return null;

  let explanation: { label: string; why: string } | null = null;
  if (data.reason === "no_trace_context") {
    explanation = { label: "No trace", why: "This kind of run is briefed without a trace." };
  } else if (data.reason === "past_retention") {
    explanation = {
      label: "Trace expired",
      why: "The briefing trace is past its retention window and was deleted.",
    };
  } else if (data.reason === "nothing_offered") {
    explanation = { label: "Nothing offered", why: "Nothing was on offer: no approved knowledge in scope." };
  }

  return (
    <Panel title="What it was told">
      {explanation !== null ? (
        <p className="runs-briefing-meta" title={explanation.why}>{explanation.label}</p>
      ) : data.traced ? (
        <>
          <BriefingList title="Shown to the run" items={data.items.filter((item) => item.shown)} />
          <BriefingList
            title="Offered and left out"
            items={data.items.filter((item) => !item.shown)}
          />
        </>
      ) : null}
    </Panel>
  );
}

function BriefingList({ title, items }: { title: string; items: BriefingItem[] }) {
  return (
    <section>
      <h3>{title}</h3>
      <ul>
        {items.map((item) => (
          <BriefingRow key={item.knowledge_id} item={item} />
        ))}
      </ul>
    </section>
  );
}

function BriefingRow({ item }: { item: BriefingItem }) {
  const [open, setOpen] = useState(false);
  const scope = item.scope_id ?? item.scope_kind;
  const signals = [
    ["text match", item.s_fts],
    ["similarity", item.s_sim],
    ["scope", item.s_scope],
    ["structure", item.s_structure],
    ["recency", item.s_recency],
    ["use", item.s_use],
  ] as const;

  return (
    <li className="runs-briefing-item">
      <p>{item.title}</p>
      <p className="runs-briefing-meta">{`${item.layer} · ${item.source} · ${scope}`}</p>
      <dl className="runs-briefing-signals">
        {signals.map(([label, value]) => (
          <div key={label}>
            <dt>{label}</dt>
            <dd>{value.toFixed(2)}</dd>
          </div>
        ))}
      </dl>
      <Button variant="quiet" aria-expanded={open} onClick={() => setOpen(!open)}>
        {open ? "Hide body" : "Show body"}
      </Button>
      {open && <p>{item.body}</p>}
    </li>
  );
}

/**
 * One decision, as a line.
 *
 * `tool_input_truncated` is rendered as words rather than as an ellipsis glued
 * to the text, for the reason the field exists at all: a command that genuinely
 * ends in `...` and one that was cut must not look the same.
 */
function StopDecisionLine({ decision, highlight }: { decision: StopDecision; highlight?: boolean }) {
  return (
    <div className={highlight ? "runs-gate-line" : "runs-gate-note"}>
      <span>{`${decision.tool_name}: ${decision.decision} (${decision.action_class})`}</span>
      {decision.reason !== null && <span>{` ${decision.reason}`}</span>}
      {decision.tool_input !== null && decision.tool_input !== "" && (
        <pre className="runs-pre">{decision.tool_input}</pre>
      )}
      {decision.tool_input_truncated && (
        <span className="runs-gate-note">cut for length; the daemon holds the rest</span>
      )}
    </div>
  );
}

/** Seconds as a person reads them. Whole minutes: nothing here turns on a second. */
function minutes(seconds: number): string {
  const whole = Math.round(seconds / 60);
  return plural(whole, "minute");
}

/* ----------------------------------------------------------------- tail -- */

/** The live well keeps the newest ~2 MB of a run's output; a long run must not grow the page without bound. */
const TAIL_TEXT_CAP = 2_000_000;

function capTail(text: string): string {
  if (text.length <= TAIL_TEXT_CAP) return text;
  const cut = text.slice(text.length - TAIL_TEXT_CAP);
  // Start on a whole line so the stream reader never sees half an event.
  const newline = cut.indexOf(String.fromCharCode(10));
  return newline === -1 ? cut : cut.slice(newline + 1);
}

/**
 * The live tail, advanced by the daemon's byte cursor.
 *
 * `next` is handed straight back on the following request. Recomputing the
 * offset from the length of the received string would drift on the first
 * non-ASCII byte the run writes — JavaScript counts UTF-16 code units and the
 * daemon counts bytes — and from that point on the tail would redraw text that
 * is already on screen.
 */
function RunTail({ id, alive, recorded }: { id: number; alive: boolean; recorded: string | null }) {
  const [since, setSince] = useState(0);
  const [text, setText] = useState("");
  const tail = useRunTail(id, since, alive);
  const chunk = tail.data;

  /**
   * Consumed by object identity, not by offset.
   *
   * react-query keeps the previous object when a refetch is deep-equal, so an
   * unchanged tail simply does not re-run this. The ref is what makes a second
   * invocation of the *same* chunk — a StrictMode remount in development — a
   * no-op rather than a duplicated paragraph.
   */
  const consumed = useRef<RunTailChunk | null>(null);
  useEffect(() => {
    if (chunk === undefined || chunk === RECORDED) return;
    if (consumed.current === chunk) return;
    consumed.current = chunk;
    if (chunk.text === "") return;
    setText((current) => capTail(current + chunk.text));
    setSince(chunk.next);
  }, [chunk]);

  const [raw, setRaw] = useState(false);
  const events = useRunEvents(text);

  /**
   * Follows the bottom while the reader is at the bottom, and stays put once they scroll up to
   * read something: a well that yanks the page back down every poll cannot be read at all.
   */
  const well = useRef<HTMLDivElement>(null);
  const pinned = useRef(true);
  // The same fact as `pinned`, as state, because "Jump to latest" is drawn from it.
  const [following, setFollowing] = useState(true);
  useEffect(() => {
    const element = well.current;
    if (element !== null && pinned.current) element.scrollTop = element.scrollHeight;
  }, [text, raw]);
  const onScroll = () => {
    const element = well.current;
    if (element === null) return;
    pinned.current = element.scrollHeight - element.scrollTop - element.clientHeight < 24;
    setFollowing(pinned.current);
  };
  const jumpToLatest = () => {
    const element = well.current;
    pinned.current = true;
    setFollowing(true);
    if (element !== null) element.scrollTop = element.scrollHeight;
  };

  return (
    <Panel
      title="Live output"
      aside={
        text !== "" && (
          <Button aria-pressed={raw} onClick={() => setRaw(!raw)}>
            Raw output
          </Button>
        )
      }
    >
      {/* A read that failed says nothing about where the output is — unlike the
          204 below, which says exactly where it is. */}
      {tail.isError && (
        <ErrorNote onRetry={() => void tail.refetch()}>
          Could not read the live tail: the {DAEMON_NAME} is not answering.
        </ErrorNote>
      )}
      {chunk === RECORDED && (
        <p className="runs-tail-note" title="No live tail: see the stored output below">
          {recorded === null ? "Recorded, none kept" : "Recorded"}
        </p>
      )}
      {text !== "" &&
        (raw ? (
          <div
            ref={well}
            onScroll={onScroll}
            className="runs-pre runs-tail"
            // A scrolling box the keyboard cannot reach cannot be read by a keyboard.
            tabIndex={0}
            role="log"
            aria-label="Live output"
          >
            {text}
          </div>
        ) : (
          <div
            ref={well}
            onScroll={onScroll}
            className="runs-events-well"
            tabIndex={0}
            role="log"
            aria-label="Live output"
          >
            {events.length === 0 ? (
              <p className="runs-tail-note">nothing to read yet</p>
            ) : (
              <RunEventList events={events} />
            )}
          </div>
        ))}
      {text !== "" && !following && (
        <p className="runs-jump">
          <Button variant="quiet" onClick={jumpToLatest}>
            Jump to latest
          </Button>
        </p>
      )}
      {text === "" && chunk !== RECORDED && !tail.isError && (
        <p className="runs-tail-note">{alive ? "nothing written yet" : "no live output was captured"}</p>
      )}
    </Panel>
  );
}

/**
 * The tail as events, parsed once per line instead of once per poll.
 *
 * Re-reading the whole buffer (up to two megabytes) on every chunk is avoided: the
 * tail only grows at its end, so the finished lines (everything up to the last
 * newline) are parsed once and kept, each poll parses only the lines added since, and the
 * unfinished last line is read on its own every time. A raw run that straddles two reads is
 * joined back into one event, which is what a single parse of the whole text would have made.
 * When the head of the text changes (`capTail` dropped the oldest lines) the cache is thrown
 * away and the text is read afresh. Event objects the cache holds keep their identity, so the
 * memoised rows beneath do not redraw.
 */
function useRunEvents(text: string): RunEvent[] {
  const cache = useRef<{ done: number; guard: string; events: RunEvent[] }>({
    done: 0,
    guard: "",
    events: [],
  });
  return useMemo(() => {
    const finished = text.lastIndexOf("\n") + 1;
    const state = cache.current;
    const intact =
      state.done <= finished && text.slice(Math.max(0, state.done - GUARD), state.done) === state.guard;
    if (!intact) cache.current = { done: 0, guard: "", events: [] };
    const held = cache.current;
    if (finished > held.done) {
      held.events = joinEvents(held.events, readRunStream(text.slice(held.done, finished)));
      held.done = finished;
      held.guard = text.slice(Math.max(0, finished - GUARD), finished);
    }
    return finished < text.length ? joinEvents(held.events, readRunStream(text.slice(finished))) : held.events;
  }, [text]);
}

/** How much of the parsed head is compared to tell that the text has only grown at its end. */
const GUARD = 64;

/** Appends `next` to `head`, merging two raw runs that met at the seam into the one a whole parse makes. */
function joinEvents(head: RunEvent[], next: RunEvent[]): RunEvent[] {
  const last = head[head.length - 1];
  const first = next[0];
  if (last?.kind === "raw" && first?.kind === "raw") {
    return [...head.slice(0, -1), { kind: "raw", text: `${last.text}
${first.text}` }, ...next.slice(1)];
  }
  return [...head, ...next];
}

/** The small label in front of an event: who is speaking, or what kind of thing this is. */
function eventLabel(event: RunEvent): string {
  switch (event.kind) {
    case "said":
      return "agent";
    case "thought":
      return "thinking";
    case "tool":
      return event.name;
    case "result":
      return event.error ? "error" : "output";
    case "done":
      return "end";
    case "meta":
      return "run";
    case "raw":
      return "text";
  }
}

function RunEventList({ events }: { events: RunEvent[] }) {
  return (
    <ol className="runs-events">
      {events.map((event, at) => (
        <RunEventRow key={at} event={event} />
      ))}
    </ol>
  );
}

const RunEventRow = memo(function RunEventRow({ event }: { event: RunEvent }) {
  const tone = event.kind === "result" || event.kind === "done" ? (event.error ? " runs-event-error" : "") : "";
  return (
    <li className={`runs-event runs-event-${event.kind}${tone}`}>
      <span className="runs-event-label">{eventLabel(event)}</span>
      <div className="runs-event-body">
        {event.kind === "tool" ? (
          event.detail !== "" && <code className="runs-event-code">{event.detail}</code>
        ) : event.kind === "result" || event.kind === "raw" ? (
          <pre className="runs-event-pre">{event.text}</pre>
        ) : (
          <p className="runs-event-text">{event.text}</p>
        )}
        {event.kind === "result" && event.more > 0 && (
          <span className="runs-event-more" title="Raw output shows them">
            … {event.more} more {pluralWord(event.more, "line")}
          </span>
        )}
      </div>
    </li>
  );
});

/* -------------------------------------------------------------- streams -- */

/**
 * What the run wrote, in the end. Collapsed, because most of the time it is
 * hundreds of lines and the answer is the gate verdict above.
 */
function StdStreams({ run }: { run: Run }) {
  const [open, setOpen] = useState(false);
  const [raw, setRaw] = useState(false);
  // The same reading the live tail gets: a finished run's stdout is the stream-json it streamed.
  const events = useMemo(() => (run.stdout === null ? [] : readRunStream(run.stdout + "\n")), [run.stdout]);
  return (
    <Panel
      title="Stored output"
      aside={
        <>
          {open && run.stdout !== null && (
            <Button aria-pressed={raw} onClick={() => setRaw(!raw)}>
              Raw output
            </Button>
          )}
          <Button aria-expanded={open} onClick={() => setOpen(!open)}>
            {open ? "Hide output" : "Show output"}
          </Button>
        </>
      }
    >
      {open ? (
        <>
          <h3 className="runs-stream-title">stdout</h3>
          {run.stdout === null ? (
            <pre className="runs-pre">nothing recorded</pre>
          ) : raw ? (
            <pre className="runs-pre">{run.stdout}</pre>
          ) : (
            <div className="runs-events-well" tabIndex={0} role="region" aria-label="Stored output">
              {events.length === 0 ? (
                <p className="runs-tail-note">nothing to read: see Raw</p>
              ) : (
                <RunEventList events={events} />
              )}
            </div>
          )}
          <h3 className="runs-stream-title">stderr</h3>
          <pre className="runs-pre">{run.stderr ?? "nothing recorded"}</pre>
        </>
      ) : (
        <p
          className="runs-tail-note"
          title={run.stdout === null && run.stderr === null ? undefined : "Usually long"}
        >
          {run.stdout === null && run.stderr === null ? "Nothing recorded" : "Hidden"}
        </p>
      )}
    </Panel>
  );
}

/* ------------------------------------------------------------- steering -- */

/**
 * Say another turn to a run that is listening.
 *
 * The *end the turns* control is beside the composer rather than hidden behind
 * a menu, because without it a steerable run cannot finish at all: it reads
 * until its stdin closes, and a conversation left open trips the progress
 * deadline and is recorded `timed_out` — a failure status, for having waited.
 */
function SteeringBox({ id, running }: { id: number; running: boolean }) {
  const steer = useSteerRun(id);
  const end = useEndTurns(id);
  const [message, setMessage] = useState("");

  // A run that is over has no channel left, so the box is not offered at all: a textarea and a
  // dead Send turn invite a message that can only be refused. What stays is the one control that
  // is still true of it, closing its input.
  if (!running) {
    return (
      <Panel title="Speak to this run">
        <div className="runs-steer">
          <p className="runs-tail-note" title="It cannot take another turn">
            Not running
          </p>
          <div className="runs-steer-actions">
            <ConfirmButton
              label="End the turns"
              confirmLabel="Stop accepting turns"
              variant="danger"
              disabled={end.isPending}
              onConfirm={() => end.mutate()}
            />
          </div>
          {end.isError && <MutationNote error={end.error} what="its turns could not be closed" />}
        </div>
      </Panel>
    );
  }

  const send = () => {
    if (message.trim() === "" || steer.isPending) return;
    steer.mutate(message.trim(), { onSuccess: () => setMessage("") });
  };

  return (
    <Panel title="Speak to this run">
      <form
        className="runs-steer"
        onSubmit={(event) => {
          event.preventDefault();
          send();
        }}
      >
        <label className="runs-field">
          <span>Next turn</span>
          <textarea
            rows={3}
            value={message}
            aria-label="Say something to this run"
            onChange={(event) => setMessage(event.target.value)}
            onKeyDown={(event) => {
              if (event.key === "Enter" && (event.ctrlKey || event.metaKey)) {
                event.preventDefault();
                send();
              }
            }}
          />
        </label>
        <div className="runs-steer-actions">
          <Button type="submit" intent="go" disabled={steer.isPending}>
            Send turn
          </Button>
          <ConfirmButton
            label="End the turns"
            confirmLabel="Stop accepting turns"
            variant="danger"
            disabled={end.isPending}
            onConfirm={() => end.mutate()}
          />
        </div>
        {steer.isError && <SteerRefusal error={steer.error} />}
        {end.isError && <MutationNote error={end.error} what="its turns could not be closed" />}
      </form>
    </Panel>
  );
}

/**
 * Why the run would not take the turn.
 *
 * The two refusals are not interchangeable and a person can act on the
 * difference: 409 is *this run is not listening* — it ended, or the channel is
 * gone — and 403 is *this run may never be spoken to*, which is a property of
 * the mode it was launched in and will not change.
 */
function SteerRefusal({ error }: { error: unknown }) {
  if (!isApiRefusal(error)) {
    return (
      <ErrorNote>
        Could not reach the {DAEMON_NAME}: the turn was not delivered.
      </ErrorNote>
    );
  }
  return (
    <RefusalNote
      refusal={error}
      sentences={{
        conflict: "this run is not listening any more: it has ended, or its channel is already closed",
        forbidden: "this run may never be spoken to: the mode it was launched in has no tools to steer",
        not_found: "there is no such run: it may have been swept",
      }}
    />
  );
}

/* --------------------------------------------------------------- notes -- */

function DetailError({ error, onRetry }: { error: unknown; onRetry?: () => void }) {
  if (isApiRefusal(error)) {
    return (
      <RefusalNote
        refusal={error}
        sentences={{ not_found: "there is no run with that number", ...daemonProse(error) }}
      />
    );
  }
  return (
    <StateView
      kind="error"
      title={`Could not reach the ${DAEMON_NAME}`}
      detail="Nothing is known about this run"
      action={onRetry !== undefined ? <Button onClick={onRetry}>Retry</Button> : undefined}
    />
  );
}

function MutationNote({ error, what }: { error: unknown; what: string }) {
  if (isApiRefusal(error)) return <RefusalNote refusal={error} sentences={daemonProse(error)} />;
  return (
    <ErrorNote>
      Could not reach the {DAEMON_NAME}: {what}.
    </ErrorNote>
  );
}

function daemonProse(refusal: ApiRefusal): Record<string, string> {
  const prose = refusal.detail.trim();
  return prose === "" || prose === refusal.code ? {} : { [refusal.code]: prose };
}

/**
 * One derived sentence about where this run got to.
 *
 * **No figures**: spend and gate state belong in the strip below, drawn as
 * themselves. The badge below names the state; only a live run needs the prose
 * "still going". What is left is what this run was for, and where it ran.
 */
function headline(run: Run): string {
  // The badge below already names the state. A terminal headline says where it ran; only a live
  // run needs a verb, because that fact is not visible at a glance in the badge's word.
  const where = run.project_id === null ? "outside any project" : `in ${run.project_id}`;
  return runIsAlive(run.status) ? `still going, ${where}` : `ran ${where}`;
}
