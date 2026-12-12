import { useEffect, useState } from "react";
import {
  composeBriefing,
  composeWaiting,
  composeWindow,
  useBriefing,
  useBriefingSnapshot,
  useMarkSeen,
  type Briefing,
} from "../data/trees";
import { Button, ErrorNote, Modal, Tip } from "../ui";

const HISTORY_KEY = "trees.briefing.snapshots";
const HISTORY_CAP = 8;

/** The snapshot ids this browser has shown, newest first. Never throws: storage can be blocked. */
function readHistory(): number[] {
  try {
    const raw = localStorage.getItem(HISTORY_KEY);
    const parsed: unknown = raw === null ? [] : JSON.parse(raw);
    return Array.isArray(parsed) ? parsed.filter((n): n is number => typeof n === "number") : [];
  } catch {
    return [];
  }
}

function remember(id: number): number[] {
  const next = [id, ...readHistory().filter((n) => n !== id)].slice(0, HISTORY_CAP);
  try {
    localStorage.setItem(HISTORY_KEY, JSON.stringify(next));
  } catch {
    // Storage is a convenience: the list simply does not persist.
  }
  return next;
}

/**
 * The briefing: what happened since the last visit, composed from the daemon's counts.
 *
 * Trees waiting on the owner are always listed, with how long they have waited. "Seen" moves the
 * global last visit; an earlier snapshot can be reopened as it was shown.
 */
export function BriefingPanel({
  open,
  onOpenChange,
}: {
  open: boolean;
  onOpenChange: (open: boolean) => void;
}) {
  const current = useBriefing(open, true);
  const markSeen = useMarkSeen();
  const [past, setPast] = useState<number[]>(() => readHistory());
  const [reopened, setReopened] = useState<number | null>(null);
  const snapshot = useBriefingSnapshot(reopened);

  const currentId = current.data?.snapshot_id;
  useEffect(() => {
    if (currentId !== undefined) setPast(remember(currentId));
  }, [currentId]);

  const shown = reopened === null ? current.data : snapshot.data;
  const failed = reopened === null ? current.isError : snapshot.isError;

  return (
    <Modal
      open={open}
      onOpenChange={onOpenChange}
      title="Briefing"
      size="lg"
      footer={
        <>
          <Button onClick={() => onOpenChange(false)}>Close</Button>
          <Tip tip="Moves your last visit to the end of this briefing, so the next one starts there.">
            <Button
              variant="primary"
              disabled={
                current.data === undefined ||
                reopened !== null ||
                markSeen.isPending ||
                markSeen.isSuccess
              }
              onClick={() => {
                if (current.data !== undefined) {
                  markSeen.mutate(current.data.snapshot_id, {
                    onSuccess: () => onOpenChange(false),
                  });
                }
              }}
            >
              Seen
            </Button>
          </Tip>
        </>
      }
    >
      {failed ? <ErrorNote>The briefing could not be read.</ErrorNote> : null}
      {markSeen.isError ? <ErrorNote>The visit could not be marked.</ErrorNote> : null}
      {shown === undefined ? null : <BriefingBody briefing={shown.briefing} />}
      {past.length > 1 || reopened !== null ? (
        <nav aria-label="Earlier briefings" className="mt-4 flex flex-wrap items-center gap-2">
          <span className="text-xs text-text-faint">Earlier</span>
          {reopened === null ? null : (
            <Button onClick={() => setReopened(null)}>Latest</Button>
          )}
          {past
            .filter((id) => id !== currentId)
            .map((id) => (
              <Button key={id} onClick={() => setReopened(id)}>
                {`#${id}`}
              </Button>
            ))}
        </nav>
      ) : null}
    </Modal>
  );
}

function BriefingBody({ briefing }: { briefing: Briefing }) {
  const lines = composeBriefing(briefing);
  const titled = [
    ["Finished", briefing.finished],
    ["Ready to merge", briefing.merge_ready],
    ["Failed", briefing.failed],
  ] as const;
  return (
    <div className="flex flex-col gap-4" data-testid="briefing-body">
      <p className="text-xs text-text-faint">{composeWindow(briefing.window)}</p>
      <ul className="flex flex-col gap-1 text-sm">
        {lines.map((line) => (
          <li key={line}>{line}</li>
        ))}
      </ul>
      {briefing.waiting.length === 0 ? null : (
        <section aria-label="Waiting for you" className="flex flex-col gap-2">
          <h3 className="text-sm font-medium">Waiting for you</h3>
          <ul className="flex flex-col gap-2">
            {briefing.waiting.map((wait) => (
              <li key={wait.decision_id} data-testid={`briefing-wait-${wait.tree_id}`}>
                <p className="text-sm">{composeWaiting(wait.title, wait.wait_human)}</p>
                <Tip tip={wait.question}>
                  <span className="text-xs text-text-faint">Why</span>
                </Tip>
              </li>
            ))}
          </ul>
        </section>
      )}
      {titled.map(([label, rows]) =>
        rows.length === 0 ? null : (
          <section key={label} aria-label={label} className="flex flex-col gap-1">
            <h3 className="text-sm font-medium">{label}</h3>
            <ul className="text-sm">
              {rows.map((row) => (
                <li key={row.tree_id}>{row.title}</li>
              ))}
            </ul>
          </section>
        ),
      )}
    </div>
  );
}

/**
 * The briefing as the shell opens: read once, and shown when it answers, so a daemon that cannot
 * produce one never opens an empty dialog over the page.
 */
export function ShellBriefing() {
  const first = useBriefing(true, false);
  const [dismissed, setDismissed] = useState(false);
  return (
    <BriefingPanel
      open={!dismissed && first.data !== undefined}
      onOpenChange={(open) => {
        if (!open) setDismissed(true);
      }}
    />
  );
}
