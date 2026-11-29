import { useState } from "react";
import { Button, Modal } from "../ui";
import { briefingLines, sinceText } from "./compose";
import { useBriefing, useBriefingSnapshot, useMarkSeen } from "./data";
import type { BriefingReply } from "./types";

/**
 * What happened since the last visit, shown when the shell opens. "Seen" is what moves the last
 * visit; closing the panel any other way leaves it, so the next open shows it again. Renders nothing
 * while loading or when the daemon has no briefing, so a failing route never blocks the shell.
 */
export function BriefingPanel() {
  const query = useBriefing();
  const [dismissed, setDismissed] = useState(false);
  const [past, setPast] = useState<number | null>(null);
  const markSeen = useMarkSeen();
  const snapshot = useBriefingSnapshot(past);

  const current = query.data;
  if (current?.briefing === undefined) return null;
  const shown: BriefingReply = past !== null && snapshot.data?.briefing !== undefined ? snapshot.data : current;
  const lines = briefingLines(shown.briefing);

  function seen() {
    markSeen.mutate(current!.snapshot_id);
    setDismissed(true);
  }

  return (
    <Modal
      open={!dismissed}
      onOpenChange={(open) => {
        if (!open) setDismissed(true);
      }}
      title="Since your last visit"
      description={sinceText(shown.briefing)}
      footer={
        <>
          {past !== null ? <Button onClick={() => setPast(null)}>Latest</Button> : null}
          <Button variant="primary" onClick={seen}>
            Seen
          </Button>
        </>
      }
    >
      <ul className="trees-briefing">
        {lines.map((line, i) => (
          <li key={i} data-kind={line.kind}>
            {line.text}
          </li>
        ))}
      </ul>
      {past === null && current.snapshot_id > 1 ? (
        <Button onClick={() => setPast(current.snapshot_id - 1)}>Previous briefing</Button>
      ) : null}
      {past !== null && past > 1 ? <Button onClick={() => setPast(past - 1)}>Older</Button> : null}
    </Modal>
  );
}
