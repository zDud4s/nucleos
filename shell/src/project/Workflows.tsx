// §spec motor-de-workflows
import { DAEMON_NAME } from "../copy";
import { useId, useState, type CSSProperties } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { isApiRefusal } from "../data/client";
import { keys } from "../data/keys";
import {
  driftingWorkflows,
  LIBRARY_HINT,
  libraryRootOf,
  NO_WORKFLOW_MEANS,
  sinceText,
  standingSentence,
  standingTone,
  useEjectWorkflow,
  useForgetWorkflow,
  consentFromRefusal,
  sameCommands,
  useInstallWorkflow,
  useProjectWorkflows,
  useUpdateWorkflow,
  useWorkflowDiff,
  useWorkflowLibrary,
  type Bundle,
  type Installed,
  type WorkflowConsent,
} from "../data/workflows";
import { useNow } from "../lib/useNow";
import { editorAvailable, openInVscode } from "../lib/vscode";
import { clockText } from "../lib/when";
import {
  Button,
  ConfirmButton,
  CopyButton,
  ErrorNote,
  Panel,
  Quiet,
  RefusalNote,
  Skeleton,
  StaleNote,
  Teach,
  Tip,
  Well,
} from "../ui";
import { useCopyToEdit, useNewWorkflow } from "../data/workflow-editor";
import { WorkflowEditor } from "./WorkflowEditor";
import { WorkflowConsentPanel } from "./WorkflowConsent";
import { ProjectDocument } from "./ProjectDocument";
import { useFocusOnMount, useInlinePanel, WorkflowChain, WorkflowGraph } from "./WorkflowGraph";

/**
 * The library, the pin, and how far the two have drifted apart.
 *
 * §6.1's model on one page: a bundle lives once in `~/.nucleos/workflows/`, a project keeps a pin
 * naming one, and ejecting takes a copy that stops receiving updates. The canvas is drawn under the
 * workflow it pictures, and the question this page answers first is *which workflow is installed in
 * this project and is it out of date?*
 *
 * **Drift is stated, never implied.** The daemon serves both hashes when they disagree, so the page
 * says what was pinned and what is there now rather than asserting a difference nobody can check.
 * §6.1 names the freeze-in-silence as the weakness of this whole model; a line saying how long a
 * copy has been on its own is the smallest honest answer to it — and it has to keep counting while
 * the page is open, which is what `useNow` is for.
 */

export interface WorkflowsProps {
  projectId: string;
}

/**
 * How often the clock is re-read: once a minute.
 *
 * The standing sentences are computed against "now", and a page left open over a weekend used to go
 * on saying "receiving no updates for 3 days" because `Date.now()` was only read at render. The
 * sentence is coarse — days at the finest — so a minute is far finer than it can show and costs
 * nothing.
 */
const NOW_EVERY_MS = 60_000;

/** An error's own words after a colon, or a full stop when it has none. */
function said(error: unknown): string {
  return error instanceof Error && error.message !== "" ? `: ${error.message}` : ".";
}

export function Workflows({ projectId }: WorkflowsProps) {
  const installed = useProjectWorkflows(projectId);
  const library = useWorkflowLibrary();
  const queryClient = useQueryClient();
  const now = useNow(NOW_EVERY_MS);
  const [openDiff, setOpenDiff] = useState<string | null>(null);
  // A workflow just created opens already editing.
  const [created, setCreated] = useState<string | null>(null);

  // Everything this page read, read again: the pins with their diffs and graphs under the project
  // prefix, and the library beside them.
  function reread() {
    void queryClient.invalidateQueries({ queryKey: keys.projects.workflows(projectId) });
    void queryClient.invalidateQueries({ queryKey: keys.workflows.all });
  }

  // A refusal is an answer and replaces the page; a failure after a good read keeps the good read on
  // screen and says it is old, rather than throwing away what was true a minute ago.
  if (installed.isError && (installed.data === undefined || isApiRefusal(installed.error))) {
    return <Unreadable projectId={projectId} error={installed.error} onRetry={reread} />;
  }
  if (installed.data === undefined) {
    return (
      <Panel>
        <Skeleton label="Reading this project's workflows" lines={4} />
      </Panel>
    );
  }

  const nothing = installed.data.length === 0;

  return (
    <>
      {installed.isError ? <StaleNote dataUpdatedAt={installed.dataUpdatedAt} /> : null}

      <div className="ws-toolbar ws-flows-bar">
        <NewWorkflow projectId={projectId} onCreated={setCreated} />
        <ReadAt at={installed.dataUpdatedAt} onReread={reread} />
      </div>

      {nothing ? (
        <NothingInstalled library={library.data} />
      ) : (
        installed.data.map((row) => (
          <InstalledRow
            key={row.name}
            projectId={projectId}
            row={row}
            now={now}
            startEditing={created === row.name}
            diffOpen={openDiff === row.name}
            onToggleDiff={() => setOpenDiff(openDiff === row.name ? null : row.name)}
          />
        ))
      )}

      {/* Folded into the empty state above when both are empty: two stacked nothings said the same
          thing twice, in two sizes, at two different indents. */}
      <div className="ws-split ws-flows-lower">
        <Library projectId={projectId} installed={installed.data} quietWhenEmpty={nothing} />
        <PinsDocument projectId={projectId} onChanged={reread} />
      </div>
    </>
  );
}

/** A new, empty workflow of this project's own: a name, then the editor. */
function NewWorkflow({ projectId, onCreated }: { projectId: string; onCreated: (name: string) => void }) {
  const create = useNewWorkflow();
  const triggerId = useId();
  const panel = useInlinePanel(triggerId);
  const [name, setName] = useState("");

  if (!panel.open) {
    return (
      <Button id={triggerId} onClick={panel.show}>
        New workflow
      </Button>
    );
  }
  const trimmed = name.trim();
  return (
    <form
      aria-label="New workflow"
      className="ws-flows-new"
      onSubmit={(event) => {
        event.preventDefault();
        if (trimmed === "") return;
        create.mutate(
          { projectId, name: trimmed },
          {
            onSuccess: () => {
              onCreated(trimmed);
              setName("");
              panel.close(false);
            },
          },
        );
      }}
    >
      <div className="flex flex-wrap items-center gap-2">
        <input
          aria-label="Workflow name"
          autoFocus
          value={name}
          spellCheck={false}
          onChange={(event) => setName(event.target.value)}
          className="ws-flows-input"
        />
        <Button type="submit" variant="primary" disabled={trimmed === "" || create.isPending}>
          Create
        </Button>
        <Button variant="quiet" onClick={() => panel.close()}>
          Cancel
        </Button>
      </div>
      {create.isError ? (
        isApiRefusal(create.error) ? (
          <RefusalNote refusal={create.error} sentences={REFUSALS} />
        ) : (
          <ErrorNote>The {DAEMON_NAME} gave no reply, so nothing was created.</ErrorNote>
        )
      ) : null}
    </form>
  );
}

/**
 * Nothing installed, and the way out of that.
 *
 * `Teach` here and a one-line `Quiet` in the State mode, over the same claim written once. The two
 * are not the same job: this is a page somebody opened meaning to install something, and that one
 * is a section of a page about how the project is now. What must not differ is what the emptiness
 * MEANS, which is why the sentence comes off the data layer rather than out of this file.
 *
 * The exit is the part that was missing — `Teach` is a title, a sentence and a way out, and it had
 * lost the third. With bundles on the machine the list under this is the way, and the folder they
 * live in opens beside it for somebody who means to write one. With none, the folder cannot be
 * opened (the daemon does not serve its absolute path, and the webview is not the authority on
 * where home is), so its path is offered to copy instead.
 *
 * The `ws-teach` wrapper strips the teach block's inline padding (the shared rule in
 * `workspace.css`, also used by Review): a Teach is built for a whole page, and here it sits over a
 * section whose heading starts flush.
 */
function NothingInstalled({ library }: { library: Bundle[] | undefined }) {
  const root = libraryRootOf(library);
  const empty = library !== undefined && library.length === 0;

  const action =
    root !== null && editorAvailable() ? (
      <Button onClick={() => void openInVscode(root, null)}>Open the library folder</Button>
    ) : empty ? (
      <LibraryPath />
    ) : undefined;

  return (
    <Panel>
      <div className="ws-teach">
        <Teach title="No workflow is installed here" action={action}>
          <Tip persist tip={NO_WORKFLOW_MEANS}>
            {empty ? "The library is empty." : "Pick one below."}
          </Tip>
        </Teach>
        <GhostChain />
      </div>
    </Panel>
  );
}

/** A dashed, unlit chain of nodes: the shape of the thing that is not here yet. Decorative. */
function GhostChain() {
  return (
    <svg className="ws-ghost" viewBox="0 0 280 96" aria-hidden="true" focusable="false">
      <path className="ws-ghost-link" d="M44 48 H116 M164 48 H236" />
      <path className="ws-ghost-link" d="M140 48 V82" />
      <rect className="ws-ghost-node" x="8" y="32" width="72" height="32" rx="8" />
      <rect className="ws-ghost-node" x="104" y="32" width="72" height="32" rx="8" />
      <rect className="ws-ghost-node" x="200" y="32" width="72" height="32" rx="8" />
      <circle className="ws-ghost-dot" cx="140" cy="86" r="4" />
    </svg>
  );
}

/**
 * The library's path, shown, with a copy control beside it.
 *
 * The path is the visible label and the button is only its icon. `CopyButton`'s own word is a bare
 * "Copy", which on a lone button says nothing about what it copies — its accessible name did, so
 * the eye and the screen reader were told two different things (WCAG 2.5.3). And a lone button
 * started a padding's width to the right of the text column above it; with the path first, the row
 * starts flush and the button's padding falls after the text instead of before it.
 */
function LibraryPath() {
  return (
    <span className="inline-flex items-center gap-1">
      <span className="font-mono text-sm text-text">{LIBRARY_HINT}</span>
      <CopyButton value={LIBRARY_HINT} label="the library path" spoken={false} />
    </span>
  );
}

/**
 * When the page last heard from the núcleo, and how to hear again.
 *
 * Nothing here polls — see `data/workflows.ts` — so the page says when it read, the one thing that
 * makes an unpolled view honest. It is re-read after every change made here and when the window
 * regains focus; a change made somewhere else (an editor, a `git pull`) shows only then, or when
 * asked for.
 */
function ReadAt({ at, onReread }: { at: number; onReread: () => void }) {
  if (at <= 0) return null;
  const when = new Date(at);
  return (
    <p className="ws-flows-read">
      <span title="Read again after each change made here and when this window regains focus.">
        Read at{" "}
        <time className="ws-figure" dateTime={when.toISOString()}>
          {clockText(at)}
        </time>
      </span>
      <Button variant="quiet" onClick={onReread}>
        Read again
      </Button>
    </p>
  );
}

/** The versions this project stands on, as the document the núcleo keeps them in. */
function PinsDocument({ projectId, onChanged }: { projectId: string; onChanged: () => void }) {
  return (
    <section aria-label="Workflow pins" className="ws-flows-cell">
      <Panel title="Workflow pins">
        <ProjectDocument projectId={projectId} name="workflow_pins" onChanged={onChanged} />
      </Panel>
    </section>
  );
}

/**
 * Why the list could not be read, in the daemon's words.
 *
 * Two of these are ordinary and one is not, and they must not read alike. A machine with no library
 * has nowhere for bundles to live; a pins document that will not read is something somebody has to
 * fix, and the parser's own words are what say which line, so the document is offered right here. A
 * núcleo that did not answer at all is a failure, and says what it was and how to ask again:
 * PRODUCT.md reads an error here as a bug report, and a bug report with no detail is noise.
 */
function Unreadable({
  projectId,
  error,
  onRetry,
}: {
  projectId: string;
  error: unknown;
  onRetry: () => void;
}) {
  if (!isApiRefusal(error)) {
    return (
      <div className="flex flex-col items-start gap-2">
        <ErrorNote>The {DAEMON_NAME} gave no reply about this project's workflows{said(error)}</ErrorNote>
        <Button onClick={onRetry}>Try again</Button>
      </div>
    );
  }
  if (error.code === "no_library") {
    return (
      <p className="max-w-prose text-sm text-text-muted">
        This machine has no folder for a workflow library.
      </p>
    );
  }
  if (error.code === "unreadable_pins") {
    return (
      <div className="flex flex-col gap-4">
        <div className="max-w-prose rounded-lg border border-tone-paused-border bg-tone-paused-bg p-4">
          <p className="text-sm text-text">This project&rsquo;s pins document does not read.</p>
          <p className="mt-1 font-mono text-xs text-text-muted">{error.detail}</p>
        </div>
        <PinsDocument projectId={projectId} onChanged={onRetry} />
      </div>
    );
  }
  return <p className="text-sm text-text-muted">No folder is recorded for this project.</p>;
}

/* ------------------------------------------------------------- installed -- */

/**
 * One installed workflow: a heading, what it stands on, what can be done, and its picture.
 *
 * A section and not a card. This was a bordered box with a tone-coloured edge, holding a bordered
 * canvas, holding a bordered inspector, holding a bordered guard — the boxes-in-boxes DESIGN.md
 * calls the system's most common structural violation. The heading carries the grouping now, and
 * the canvas is the one box left, because it is an instrument and needs an edge to be read against.
 */
function InstalledRow({
  projectId,
  row,
  now,
  diffOpen,
  onToggleDiff,
  startEditing = false,
}: {
  projectId: string;
  row: Installed;
  now: number;
  diffOpen: boolean;
  onToggleDiff: () => void;
  /** Open already editing: a workflow that was just created. */
  startEditing?: boolean;
}) {
  const eject = useEjectWorkflow();
  const copyToEdit = useCopyToEdit();
  const [editing, setEditing] = useState(startEditing);
  const update = useUpdateWorkflow();
  const queryClient = useQueryClient();
  const forget = useForgetWorkflow();
  const library = useWorkflowLibrary();
  const ejectId = useId();
  const guard = useInlinePanel(ejectId);
  // The step between asking for a version and taking it: the commands it runs, to be read first.
  // Which version it is for is part of the state, so the button that finally acts sends exactly
  // the version whose commands were on screen.
  const [review, setReview] = useState<{
    version: string;
    kind: "update" | "follow" | "replace";
  } | null>(null);

  // Where the origin actually IS on this machine, which is not what `origin` on the pin says: that
  // is a coordinate for a machine that does not have the bundle, and this is a path for the one
  // that does. §6.3's second exit needs the second, and there is nothing to open when the library
  // has nothing at that coordinate — which is precisely the `missing` case.
  const originPath =
    library.data?.find((bundle) => bundle.name === row.name && bundle.version === row.version)
      ?.path ?? null;

  const tone = standingTone(row.standing);
  const failed = [eject, copyToEdit, update, forget].find((mutation) => mutation.isError);
  const adopted = row.origin.startsWith("adopted:");
  const overrides = row.overridden_nodes;

  return (
    <section
      aria-label={`${row.name} workflow`}
      className="ws-flow"
      style={{ "--flow-tone": `var(--tone-${tone}-fg)` } as CSSProperties}
    >
      <Panel
        title={row.name}
        aside={
          <>
            <span className="ws-figure ws-flow-version" title={row.description ?? undefined}>{row.version}</span>
            {/*
              The standing, in its tone: it is the answer to "is this all right?". A `StateBadge`
              is the right shape and waits on a `workflow_standing` domain in the state map, which
              this page does not own. The word is the signal; the dot only repeats it.
            */}
            <span className="ws-flow-standing" style={{ color: `var(--tone-${tone}-fg)` }}>
              <span className="ws-dot" aria-hidden="true" style={{ background: `var(--tone-${tone}-fg)` }} />
              {row.standing}
            </span>
          </>
        }
      >
      <p className="ws-flow-says">{standingSentence(row, now)}</p>

      {/* The overlay, counted: the canvas draws each override, the count says so up here. */}
      {overrides > 0 ? (
        <p className="ws-flow-says">
          {overrides} {overrides === 1 ? "node" : "nodes"} overridden by this project
          {row.disabled_nodes > 0 ? `, ${row.disabled_nodes} switched off` : ""}
        </p>
      ) : null}

      {/*
        Both hashes, inline, and only when they disagree. Serving them is what makes "this
        changed" a claim somebody can check instead of one they have to take on trust.
      */}
      {row.standing === "drifted" && row.origin_hash !== null ? (
        <p className="ws-flow-facts">
          <span>
            pinned <span>{shortHash(row.hash)}</span>
          </span>
          <span>
            in the library <span>{shortHash(row.origin_hash)}</span>
          </span>
        </p>
      ) : null}

      {row.standing === "missing" ? (
        <p className="ws-flow-says">
          Came from <span className="ws-mono">{row.origin}</span>
        </p>
      ) : null}

      {row.owns.length > 0 ? (
        <p className="ws-flow-says">
          Authors{" "}
          {row.owns.map((path, index) => (
            <span key={path}>
              {index > 0 ? ", " : null}
              <span className="ws-mono">{path}</span>
            </span>
          ))}
        </p>
      ) : null}

      <div className="ws-toolbar ws-flow-actions">
        {row.update_available !== null ? (
          <Button
            disabled={update.isPending}
            onClick={() => setReview({ version: row.update_available ?? row.version, kind: "update" })}
          >
            Update to {row.update_available}
          </Button>
        ) : null}

        {row.standing === "drifted" ? (
          <Button
            disabled={update.isPending}
            onClick={() => setReview({ version: row.version, kind: "follow" })}
          >
            Follow the library again
          </Button>
        ) : null}

        {row.standing === "ejected" ? (
          <>
            <Button aria-expanded={diffOpen} onClick={onToggleDiff}>
              {diffOpen ? "Hide the diff" : "See the diff"}
            </Button>
            {/*
              Update after the diff and never before it: for an ejected workflow this REPLACES the
              copy, which is what update means and why the thing that shows what would be lost sits
              to its left. It opens the commands the library's copy runs, and the interlock lives
              on the button there — the most destructive click on the page, and the one that also
              swaps in text this project has not read.
            */}
            <Button
              disabled={update.isPending}
              onClick={() => setReview({ version: row.update_available ?? row.version, kind: "replace" })}
            >
              Replace with the library's
            </Button>
          </>
        ) : guard.open ? null : (
          <Button id={ejectId} disabled={eject.isPending} onClick={guard.show}>
            Eject
          </Button>
        )}

        {/*
          The visual editor. An ejected copy opens it straight away; a pin still tied to the library
          has to leave it first (the same eject, behind its own hold), and an adopted one is copied.
        */}
        {editing || row.standing === "missing" ? null : row.standing === "ejected" && !adopted ? (
          <Button onClick={() => setEditing(true)}>Edit</Button>
        ) : adopted ? (
          <Tip tip="Makes a copy of this workflow in the project, and edits the copy.">
            <ConfirmButton
              variant="ghost"
              label="Copy to edit"
              confirmLabel="Copy it and edit"
              disabled={copyToEdit.isPending}
              onConfirm={() =>
                copyToEdit.mutate({ projectId, name: row.name }, { onSuccess: () => setEditing(true) })
              }
            />
          </Tip>
        ) : (
          <Tip tip="Ejecting gives this project its own copy, and it stops receiving updates.">
            <ConfirmButton
              variant="ghost"
              label="Eject to edit"
              confirmLabel="Eject and edit"
              disabled={eject.isPending}
              onConfirm={() =>
                eject.mutate({ projectId, name: row.name }, { onSuccess: () => setEditing(true) })
              }
            />
          </Tip>
        )}

        {/*
          Also an interlock. Removing the pin takes this project's overrides with it — they live on
          the pin — and it happened on one click. An ejected copy is never deleted by this (the
          daemon refuses to delete somebody's files as a side effect of a list operation), so the
          armed label only names what is actually lost.
        */}
        <span className="ws-flow-end">
          <ConfirmButton
            variant="quiet"
            label="Stop using it"
            confirmLabel={
              overrides > 0
                ? `Stop: ${overrides} ${overrides === 1 ? "override goes" : "overrides go"} with the pin`
                : "Stop: remove the pin"
            }
            disabled={forget.isPending}
            onConfirm={() => forget.mutate({ projectId, name: row.name })}
          />
        </span>
      </div>

      {review === null ? null : (
        <WorkflowConsentPanel
          projectId={projectId}
          name={row.name}
          version={review.version}
          confirmLabel={
            review.kind === "update"
              ? `Agree and update to ${review.version}`
              : review.kind === "follow"
                ? "Agree and follow the library again"
                : "Replace: this copy's edits are lost"
          }
          holdLabel={review.kind === "replace" ? "Replace: this copy's edits are lost" : undefined}
          pending={update.isPending}
          sentences={REFUSALS}
          onCancel={() => setReview(null)}
          onConfirm={() =>
            mutateWithConsent(
              update,
              { projectId, name: row.name, version: review.version },
              queryClient.getQueryData<WorkflowConsent>(
                keys.projects.workflowConsent(projectId, row.name, review.version),
              ),
              () => setReview(null),
            )
          }
        />
      )}

      {guard.open ? (
        <EjectGuard
          pending={eject.isPending}
          originPath={originPath}
          onCancel={() => guard.close()}
          onEject={() => {
            guard.close();
            eject.mutate({ projectId, name: row.name });
          }}
          onEditOrigin={() => guard.close()}
        />
      ) : null}

      {/*
        A refusal is the middle weight, and a failure is not one. `RefusalNote` takes the núcleo's
        considered "no" with its code in mono; `REFUSALS` is this route's own sentences, because only
        the route knows which ceiling it hit. Anything that is not a refusal used to be dropped on
        the floor — the núcleo going away mid-click left the row showing its old state as if nothing
        had been asked.
      */}
      {failed === undefined ? null : isApiRefusal(failed.error) ? (
        <RefusalNote refusal={failed.error} sentences={REFUSALS} />
      ) : (
        <ErrorNote>The {DAEMON_NAME} gave no reply, so this may not have happened{said(failed.error)}</ErrorNote>
      )}

      {diffOpen ? <Diff projectId={projectId} name={row.name} /> : null}
      </Panel>

      {/*
        The canvas, under the workflow it draws. Not a separate page and not a tab: the picture and
        the sentence about where the bundle stands are the same subject, and a surface that
        separated them would make somebody hold the standing in their head while looking at the
        graph.

        Only for a workflow this machine can actually produce a graph for. A `missing` pin has
        nothing to draw and the heading above already says what it is missing.
      */}
      {editing ? (
        <WorkflowEditor projectId={projectId} name={row.name} onExit={() => setEditing(false)} />
      ) : row.standing === "missing" ? null : (
        <WorkflowGraph
          projectId={projectId}
          name={row.name}
          originPath={originPath}
          ejected={row.standing === "ejected"}
        />
      )}
    </section>
  );
}

const REFUSALS: Record<string, string> = {
  kill_switch: "the emergency stop is engaged, and this writes into the project's folder.",
  no_project_root: `the ${DAEMON_NAME} has no folder recorded for this project.`,
  no_library: "this machine has no workflow library.",
  no_such_bundle: "the library has no bundle at that version.",
  not_installed: "this project does not use that workflow.",
  revision_conflict: "the files changed on disk since they were read.",
  not_ejected: "only this project's own copy can be edited: eject it first.",
  adopted: "this workflow is adopted: copy it to edit.",
  not_adopted: "this workflow is not adopted, so there is nothing to copy.",
  already_exists: "a workflow with that name already exists.",
  bad_graph: "that graph cannot be written.",
  bad_body_path: "an instructions file points outside the workflow's folder.",
  body_too_large: "an instructions file is too large.",
  already_ejected: "this project already has its own copy: the diff is the thing to look at.",
  bad_name: "that is not a usable workflow name.",
  invalid_graph: "this version's graph does not parse, so its commands cannot be listed.",
  consent_required:
    "the commands changed since they were listed, so nothing was agreed to: open the step again and read them.",
  internal: `the ${DAEMON_NAME} hit an error of its own.`,
};

/**
 * Run a pin change the person agreed to on the consent panel.
 *
 * The daemon recomputes the command listing at POST time and answers `422 consent_required` with
 * the digest it would accept. The panel's listing is what the person read, so the digest is sent
 * back only when the daemon's listing carries exactly the commands that were on screen; anything
 * else stays a refusal, because a digest for text nobody read is not consent.
 */
function mutateWithConsent<V extends { consentDigest?: string }>(
  mutation: {
    mutate: (
      variables: V,
      options?: { onSuccess?: () => void; onError?: (error: unknown) => void },
    ) => void;
  },
  variables: V,
  shown: WorkflowConsent | undefined,
  onSuccess: () => void,
): void {
  mutation.mutate(variables, {
    onSuccess,
    onError: (error) => {
      const refused = consentFromRefusal(error);
      if (refused === null || shown === undefined || !sameCommands(shown, refused.consent)) return;
      mutation.mutate({ ...variables, consentDigest: refused.digest }, { onSuccess });
    },
  });
}

/**
 * §6.3's guard, inline and never a modal.
 *
 * Three exits, and the middle one is the point: **most of the time what somebody wants is to
 * improve the workflow, not to diverge from it.** Offering both side by side is what makes ejecting
 * a deliberate choice instead of the path of least resistance — and the sentence says what is
 * actually given up, which is future updates rather than anything visible today.
 *
 * Inline because §3.2 of the 2026-08-17 frontend spec is older and stronger than the convenience of
 * a dialog: a modal takes the page away to ask a question about something on it. It takes focus on
 * arrival and Escape closes it, which hands focus back to `eject` — see `useInlinePanel`.
 *
 * A well, not a bordered box: the classes are `Well`'s, written out, because the primitive does not
 * take the ref, role and key handler a focusable group needs.
 */
function EjectGuard({
  pending,
  originPath,
  onCancel,
  onEject,
  onEditOrigin,
}: {
  pending: boolean;
  /** Where the bundle is on this machine, or `null` when this machine does not have it. */
  originPath: string | null;
  onCancel: () => void;
  onEject: () => void;
  onEditOrigin: () => void;
}) {
  const self = useFocusOnMount<HTMLDivElement>();
  return (
    <div
      ref={self}
      role="group"
      aria-label="Eject or edit in the library"
      tabIndex={-1}
      onKeyDown={(event) => {
        if (event.key !== "Escape") return;
        event.stopPropagation();
        onCancel();
      }}
      className="ui-well ui-well-reading flex max-w-prose flex-col gap-2"
    >
      <div className="flex flex-wrap items-center gap-3">
        <Button
          disabled={pending}
          onClick={onEject}
          title="Gives this project its own copy, which stops receiving library updates."
        >
          Eject and edit
        </Button>
        {/* Hidden on a remote device: VS Code opens on the main machine only. */}
        {editorAvailable() ? (
          <Button
            disabled={originPath === null}
            onClick={() => {
              if (originPath === null) return;
              // The library path, not the project's. `openInVscode` is the same door layer 2 uses for
              // everything this app does not author — and a bundle in the library is the clearest
              // case of that there is.
              void openInVscode(originPath, null);
              onEditOrigin();
            }}
          >
            Edit in the library
          </Button>
        ) : null}
        <Button variant="quiet" onClick={onCancel}>
          Cancel
        </Button>
      </div>
    </div>
  );
}

/** The drift, file by file. */
function Diff({ projectId, name }: { projectId: string; name: string }) {
  const diff = useWorkflowDiff(projectId, name);

  if (diff.isError) {
    return isApiRefusal(diff.error) ? (
      <RefusalNote refusal={diff.error} sentences={REFUSALS} />
    ) : (
      <ErrorNote>The {DAEMON_NAME} could not compare the two copies{said(diff.error)}</ErrorNote>
    );
  }
  if (diff.data === undefined) {
    return <p className="text-sm text-text-faint">Comparing…</p>;
  }
  if (diff.data.changes.length === 0) {
    return (
      <p className="text-xs text-text-muted">
        Identical to {diff.data.origin_version} in the library, but still frozen.
      </p>
    );
  }

  /*
    A well, and it was a well with a border — which is the one mistake `Well` exists to stop, because
    an outline makes a box read as sitting ON the surface rather than as being cut into it.

    `reads` because the two halves have two authors. The sentence framing the comparison is prose
    somebody wrote; the file list under it is the núcleo's answer and carries its own mono, so the
    face keeps saying which is which instead of setting the whole box in the machine's.

    The change words are no longer coloured. `added` was Acting Green — "really executing, right
    now" — and `changed` was Held Ember, and neither is a state; the word already says which.
  */
  return (
    <Well as="div" reads>
      <p className="text-xs text-text-muted">
        Against {diff.data.origin_version} in the library.
      </p>
      <ul className="mt-2 flex flex-col gap-0.5">
        {diff.data.changes.map((change) => (
          <li key={change.path} className="flex items-baseline gap-2 font-mono text-xs">
            <span className="w-14 shrink-0 text-text">{change.change}</span>
            <span className="text-text-muted">{change.path}</span>
          </li>
        ))}
      </ul>
      {diff.data.unchanged > 0 ? (
        <p className="mt-2 text-xs text-text-muted">
          {diff.data.unchanged} other {diff.data.unchanged === 1 ? "file" : "files"} identical.
        </p>
      ) : null}
    </Well>
  );
}

/* --------------------------------------------------------------- library -- */

/** What is on this machine, and what installing one would mean. */
function Library({
  projectId,
  installed,
  quietWhenEmpty,
}: {
  projectId: string;
  installed: Installed[];
  /** Nothing installed either: the empty state above already says all of this. */
  quietWhenEmpty: boolean;
}) {
  const library = useWorkflowLibrary();
  const install = useInstallWorkflow();
  const queryClient = useQueryClient();
  // The bundle whose commands are on screen, waiting to be agreed to. One at a time.
  const [reviewing, setReviewing] = useState<Bundle | null>(null);

  if (library.isError) {
    // A refusal here was already said above when the project's own listing failed for the same
    // reason; saying it twice would be the page arguing with itself. A failure was not.
    return isApiRefusal(library.error) ? null : (
      <ErrorNote>The {DAEMON_NAME} gave no reply about the library{said(library.error)}</ErrorNote>
    );
  }
  if (library.data === undefined) {
    return (
      <Panel title="On this machine">
        <Skeleton label="Reading the library" lines={3} />
      </Panel>
    );
  }
  if (library.data.length === 0 && quietWhenEmpty) return null;

  const pinned = new Map(installed.map((row) => [row.name, row.version]));

  return (
    <section aria-label="On this machine" className="ws-flows-cell">
      <Panel title="On this machine" aside={<span className="ws-figure">{library.data.length}</span>}>
        {library.data.length === 0 ? (
          <div className="ws-toolbar">
            <span className="ws-flow-says">The library is empty.</span>
            <LibraryPath />
          </div>
        ) : (
          <ul className="ws-list" aria-label="Workflow bundles on this machine">
            {library.data.map((bundle) => (
              <LibraryRow
                key={`${bundle.name}@${bundle.version}`}
                bundle={bundle}
                pinnedVersion={pinned.get(bundle.name) ?? null}
                pending={install.isPending}
                onInstall={() => setReviewing(bundle)}
              />
            ))}
          </ul>
        )}
      {reviewing === null ? null : (
        <WorkflowConsentPanel
          key={`${reviewing.name}@${reviewing.version}`}
          projectId={projectId}
          name={reviewing.name}
          version={reviewing.version}
          confirmLabel={
            pinned.has(reviewing.name)
              ? `Agree and use ${reviewing.version} instead`
              : "Agree and use here"
          }
          pending={install.isPending}
          sentences={REFUSALS}
          onCancel={() => setReviewing(null)}
          onConfirm={() =>
            mutateWithConsent(
              install,
              { projectId, name: reviewing.name, version: reviewing.version },
              queryClient.getQueryData<WorkflowConsent>(
                keys.projects.workflowConsent(projectId, reviewing.name, reviewing.version),
              ),
              () => setReviewing(null),
            )
          }
        />
      )}
      {install.isError ? (
        isApiRefusal(install.error) ? (
          <RefusalNote refusal={install.error} sentences={REFUSALS} />
        ) : (
          <ErrorNote>The {DAEMON_NAME} gave no reply, so nothing was installed{said(install.error)}</ErrorNote>
        )
      ) : null}
      </Panel>
    </section>
  );
}

function LibraryRow({
  bundle,
  pinnedVersion,
  pending,
  onInstall,
}: {
  bundle: Bundle;
  pinnedVersion: string | null;
  pending: boolean;
  onInstall: () => void;
}) {
  const isPinned = pinnedVersion === bundle.version;

  /*
    `layout="line"` because the parts sit on one baseline: name, version, description, and the
    gesture pushed to the far end. The description takes what is left and gives way first, so a
    long one wraps under itself instead of pushing the button off the row.
  */
  return (
    <li className="ws-li">
      <span className="ws-li-name">
        {bundle.name}
        {bundle.description !== null ? (
          <span className="ws-li-meta ws-flow-desc"> {bundle.description}</span>
        ) : null}
      </span>
      <span className="ws-li-val">{bundle.version}</span>
      {isPinned ? (
        <span className="ws-li-val" data-tone="active">
          used here
        </span>
      ) : (
        /*
          One workflow per name, so installing a different version of one already in use is a
          change rather than an addition — and the button says which, because "install" over
          something that is working is the click somebody regrets.
        */
        <Button disabled={pending} onClick={onInstall}>
          {pinnedVersion === null ? "Use here" : `Use ${bundle.version} instead`}
        </Button>
      )}
    </li>
  );
}

/**
 * The Estado mode's panel: what is installed, and whether anything about it needs looking at.
 *
 * Not the whole surface above. §4.5 asks for the installed workflow as a chain with the running
 * node lit, and the chain needs the graph — so what stands here until then is the half that is
 * already answerable, plus a line saying what is missing and why.
 */
export function WorkflowSummary({ projectId }: { projectId: string }) {
  const installed = useProjectWorkflows(projectId);
  const now = useNow(NOW_EVERY_MS);

  if (installed.isError || installed.data === undefined) {
    return (
      <p className="text-sm text-text-faint">
        {installed.isError
          ? `The ${DAEMON_NAME} did not say which workflows this project uses.`
          : "Reading this project's workflows…"}
      </p>
    );
  }

  if (installed.data.length === 0) {
    /*
      A dashed box around two sentences was the loudest thing on this page about the one section
      with nothing in it. The sentence that makes the emptiness a state rather than a gap is kept
      and moved behind the question; what is left is the fact.
    */
    return <Quiet says="none installed">{NO_WORKFLOW_MEANS}</Quiet>;
  }

  return (
    <div className="flex flex-col gap-2">
      {installed.data.map((row) => (
        <div
          key={row.name}
          className="flex flex-wrap items-baseline gap-x-3 gap-y-1 rounded-lg border bg-surface px-4 py-3"
          style={{ borderColor: `var(--tone-${standingTone(row.standing)}-border)` }}
        >
          <span className="text-sm text-text">{row.name}</span>
          <span className="font-mono text-xs text-text-faint">{row.version}</span>
          <span className="text-xs text-text-muted">{standingSentence(row, now)}</span>
          {row.ejected_at !== null && row.standing === "ejected" ? (
            <span className="ml-auto text-xs text-text-faint">
              frozen {sinceText(row.ejected_at, now)}
            </span>
          ) : null}
          {/*
            §4.5's miniature. The same reading as the canvas in the Workflows mode, at a fraction of
            the ink — the question here is *how is this now*, and the answer is a glance.

            Nothing lights yet: which node a run is on is execution semantics, which §14 keeps for
            the second spec. The chain is drawn now because the shape of the workflow is worth
            knowing on its own, and because a lit node is then one prop rather than a redraw.
          */}
          {row.standing === "missing" ? null : (
            <div className="basis-full">
              <WorkflowChain projectId={projectId} name={row.name} />
            </div>
          )}
        </div>
      ))}
    </div>
  );
}

/** Enough of a hash to compare two by eye, which is all this is ever used for. */
function shortHash(hash: string): string {
  return hash.replace(/^sha256:/, "").slice(0, 12);
}

/** Re-exported so `ModeState` can lead with drift without importing the data layer twice. */
export { driftingWorkflows };
