import { useState } from "react";
import { Button, StateBadge, Disclosure, PageHeader, QueryState, Tip } from "../ui";
import { clock, costText, gatesText, plural, timelineRow, waitingLine } from "./compose";
import { useAuthorize, useBranchJournal, useTreesOverview } from "./data";
import type { BranchOverview, JournalEntry, TreeOverview, TreeWaiting } from "./types";

/** The Trees screen: one card per tree, what it needs from the owner first. */
export function Trees() {
  const query = useTreesOverview();
  const trees = query.data?.trees ?? [];
  const waiting = trees.filter((t) => t.waiting_on_owner).length;
  return (
    <section className="trees-page">
      <PageHeader
        title="Trees"
        headline={waiting > 0 ? `${plural(waiting, "tree")} waiting on you` : undefined}
      />
      <QueryState query={query} label="trees" empty="No trees yet." isEmpty={(d) => d.trees.length === 0}>
        {() => (
          <ul className="trees-list">
            {trees.map((tree) => (
              <li key={tree.id}>
                <TreeCard tree={tree} />
              </li>
            ))}
          </ul>
        )}
      </QueryState>
    </section>
  );
}

/** Title, state, cost and the wait. A fallback title is dimmed: the tree has no name of its own. */
export function TreeCard({ tree }: { tree: TreeOverview }) {
  return (
    <article className="trees-card" aria-label={tree.title}>
      <header className="trees-card-head">
        <h2 className={tree.title_is_fallback ? "trees-title trees-title-fallback" : "trees-title"}>{tree.title}</h2>
        <StateBadge domain="job" state={tree.state} />
        <Tip tip={`${plural(tree.cost.runs, "run")}${tree.cost.unmeasured_runs > 0 ? `, ${tree.cost.unmeasured_runs} without a price` : ""}`}>
          <span className="trees-cost">{costText(tree.cost)}</span>
        </Tip>
      </header>
      {tree.purpose !== null && !tree.title_is_fallback ? <p className="trees-purpose">{tree.purpose}</p> : null}
      {tree.waiting.map((w) => (
        <WaitingBlock key={w.decision_id} wait={w} />
      ))}
      <ul className="trees-branches">
        {tree.branches.map((b) => (
          <li key={b.name}>
            <BranchCard tree={tree.id} branch={b} />
          </li>
        ))}
      </ul>
    </article>
  );
}

/** "Waiting on you for X", the question as asked, and what the owner can do about it. */
function WaitingBlock({ wait }: { wait: TreeWaiting }) {
  const authorize = useAuthorize();
  return (
    <div className="trees-waiting" role="group" aria-label="Waiting on you">
      <strong>{waitingLine(wait)}</strong>
      {wait.branch !== null ? <span className="trees-wait-branch"> · {wait.branch}</span> : null}
      <p className="trees-question">{wait.question}</p>
      <div className="trees-actions">
        {wait.is_widen_request ? (
          <Tip tip="Adds the refused files to this branch's paths and lets it carry on.">
            {({ tipId }) => (
              <Button
                variant="primary"
                aria-describedby={tipId}
                disabled={authorize.isPending || authorize.isSuccess}
                onClick={() => authorize.mutate(wait.decision_id)}
              >
                Authorize
              </Button>
            )}
          </Tip>
        ) : null}
        <DiffPanel wait={wait} />
      </div>
      {authorize.isError ? <p role="alert">Could not authorize. Try again.</p> : null}
    </div>
  );
}

/**
 * View diff. The daemon has no diff of a tree branch against its feature branch, so this shows what
 * it does know: the full request, which names the files outside the fence.
 */
function DiffPanel({ wait }: { wait: TreeWaiting }) {
  return (
    <Disclosure label="View diff">
      <pre className="trees-diff">{wait.question}</pre>
    </Disclosure>
  );
}

/** The three owner sentences, gates and the journal of one branch. */
export function BranchCard({ tree, branch }: { tree: string; branch: BranchOverview }) {
  const [full, setFull] = useState(false);
  const gates = gatesText(branch.gates);
  const sentences: [string, string | null][] = [
    ["Purpose", branch.purpose],
    ["What it did", branch.what_it_did],
    ["What changes for you", branch.what_changes_for_you],
  ];
  return (
    <div className="trees-branch" role="group" aria-label={branch.name}>
      <header className="trees-branch-head">
        <h3>{branch.name}</h3>
        {branch.state !== null ? <span className="trees-chip">{branch.state}</span> : null}
        {gates !== null ? (
          <Tip tip={branch.gates.last_failure ?? `Last gate: ${branch.gates.last_status ?? "none"}`}>
            <span className="trees-chip" data-green={branch.gates.green === branch.gates.total}>{gates}</span>
          </Tip>
        ) : null}
      </header>
      <dl className="trees-sentences">
        {sentences.map(([label, text]) =>
          text === null ? null : (
            <div key={label}>
              <dt>{label}</dt>
              <dd>{text}</dd>
            </div>
          ),
        )}
      </dl>
      <Disclosure label="Timeline" onOpenChange={setFull}>
        <Timeline entries={branch.timeline} />
        {full ? <FullJournal tree={tree} branch={branch.name} /> : null}
      </Disclosure>
    </div>
  );
}

/** Everything the branch wrote, fetched only once the timeline is opened. */
function FullJournal({ tree, branch }: { tree: string; branch: string }) {
  const journal = useBranchJournal(tree, branch, true);
  if (journal.data === undefined) return null;
  return (
    <Disclosure label={`All entries (${journal.data.entries.length})`}>
      <Timeline entries={journal.data.entries} />
    </Disclosure>
  );
}

/** Journal entries as time, kind and the text as written. */
export function Timeline({ entries }: { entries: JournalEntry[] }) {
  if (entries.length === 0) return <p className="trees-empty">Nothing written yet.</p>;
  return (
    <ol className="trees-timeline">
      {entries.map((e) => {
        const row = timelineRow(e);
        return (
          <li key={row.key}>
            <time dateTime={e.at}>{clock(e.at)}</time> <span className="trees-chip">{row.kind}</span> {row.text}
          </li>
        );
      })}
    </ol>
  );
}
