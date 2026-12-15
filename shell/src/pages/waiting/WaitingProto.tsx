/**
 * Prototype of the living waiting view (diagramas-vivos spec §2 D3): a detail panel, closed until asked
 * for, so the Waiting page reads nothing extra. It draws what each answer does; answering stays in
 * the queues.
 */
import { useState } from "react";

import { useActionApprovals } from "../../data/waiting";
import { DvRoot, FUTURE_DASH, Glyph, LinkPath, hueFor, opacityForAge } from "../../diagrams/common";
import { Tip } from "../../ui";
import { BlockingGraph } from "./BlockingGraph";
import { useBlocking } from "./blockingData";
import { buildRows, type BlockingRow, type MachineAnswer } from "./blockingModel";
import "./blocking.css";

export function WaitingProto({ project }: { project?: string }) {
  const [open, setOpen] = useState(false);
  return (
    <section className="blocking">
      <button type="button" className="blocking-toggle" aria-expanded={open} onClick={() => setOpen((o) => !o)}>
        What unblocks
      </button>
      {open && <Panel project={project} />}
    </section>
  );
}

function Panel({ project }: { project?: string }) {
  const { blocking, trees, after, treesFailed } = useBlocking();
  const approvals = useActionApprovals();
  const [picked, setPicked] = useState<string | null>(null);

  if (!blocking.data) {
    return <p className="blocking-note">{blocking.isError ? "Could not read what is blocked." : "Reading…"}</p>;
  }
  // Items without a project (trees, some asks) belong to every filter.
  const items = blocking.data.items.filter((i) => !project || i.project_id === null || i.project_id === project);
  const rows = buildRows(items, trees, after);
  const current = rows.find((r) => r.key === picked) ?? rows[0];
  // Only an action approval can be refused two ways; team actions and recruits share its family.
  const isAction = (row: BlockingRow) =>
    row.item.family === "proposals" && (approvals.data ?? []).some((p) => String(p.id) === row.item.id);

  return (
    <DvRoot className="blocking-panel">
      {blocking.isError && <p className="blocking-note">Could not refresh; showing the last read.</p>}
      {treesFailed && <p className="blocking-note">Some trees could not be read; links may be missing.</p>}
      {current === undefined ? (
        <p className="blocking-note">Nothing is waiting.</p>
      ) : (
        <>
          <BlockingGraph rows={rows} selected={current.key} onSelect={setPicked} />
          {isAction(current) && <Outcomes row={current} />}
        </>
      )}
      <MachineAnswers answers={blocking.data.machine_answers} />
    </DvRoot>
  );
}

const FROM = { x: 16, y: 16 };
const TO = { x: 120, y: 16 };

function Outcome({ name, tip, after, onward }: { name: "approve" | "continue" | "reject"; tip: string; after: string; onward: boolean }) {
  // Every answer is still an option, so what it would do is dashed.
  return (
    <li className="blocking-outcome" data-outcome={name} data-run={onward ? "continues" : "ends"}>
      <span className="blocking-label">{name === "continue" ? "continue without" : name}</span>
      <Tip tip={tip}>
        <svg width={140} height={32} role="img" aria-label={tip}>
          {onward ? (
            <>
              <circle cx={FROM.x} cy={FROM.y} r={7} fill={hueFor(name === "approve" ? "cancelled" : "waiting")} />
              <LinkPath from={{ x: FROM.x + 7, y: FROM.y }} to={{ x: TO.x - 7, y: TO.y }} linkKey={name} future />
              <circle cx={TO.x} cy={TO.y} r={7} fill="none" stroke={hueFor("running")} strokeWidth={1.5} strokeDasharray={FUTURE_DASH} />
            </>
          ) : (
            <g style={{ color: hueFor("cancelled") }}>
              <circle cx={FROM.x} cy={FROM.y} r={9} fill="none" stroke="currentColor" strokeWidth={1.5} strokeDasharray={FUTURE_DASH} />
              <Glyph x={FROM.x} y={FROM.y} kind="failed" />
            </g>
          )}
        </svg>
      </Tip>
      <span className="blocking-label">{after}</span>
    </li>
  );
}

function Outcomes({ row }: { row: BlockingRow }) {
  const run = row.item.run_id === null ? "the run" : `run #${row.item.run_id}`;
  return (
    <ul className="blocking-outcomes" aria-label={`Answers to ${row.item.title}`}>
      <Outcome name="approve" onward after="new run" tip={`A new run takes over; ${run} is marked superseded.`} />
      <Outcome name="continue" onward after="same run goes on" tip={`${run} continues in the same conversation, without the action.`} />
      <Outcome name="reject" onward={false} after="run ends" tip={`${run} ends.`} />
    </ul>
  );
}

function MachineAnswers({ answers }: { answers: MachineAnswer[] }) {
  if (answers.length === 0) return null;
  const now = Date.now();
  return (
    <ul className="blocking-machine" aria-label="Answered by a machine">
      {answers.map((a) => (
        <li key={`${a.family}:${a.id}`} style={{ opacity: opacityForAge(now - Date.parse(a.at)) }}>
          <Tip tip={`${a.answered_by} answered${a.answer ? ` ${a.answer}` : ""} at ${a.at}`}>
            <svg width={18} height={18} aria-hidden="true">
              <circle cx={9} cy={9} r={7} fill="none" stroke={hueFor("done")} strokeWidth={1.5} />
              {a.answer === "allow" && <Glyph x={9} y={9} kind="done" size={10} />}
              {a.answer === "deny" && <Glyph x={9} y={9} kind="failed" size={10} />}
            </svg>
          </Tip>
          <span className="blocking-label">{a.title}</span>
          <span className="blocking-who">{a.answered_by}</span>
        </li>
      ))}
    </ul>
  );
}
