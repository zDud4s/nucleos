import type { ReactNode } from "react";
import { CircleX, Minus, Plus } from "lucide-react";
import { isKnownEvidence, type KnownEvidence, type ListMark, type WaitingEvidence } from "../../data/waiting-items";

/** Hyphenated identifiers like node-leaf-3 must not break at their hyphens. */
function noBreakIds(text: string): ReactNode[] {
  return text.split(/(\S*\w-\w\S*)/).map((part, i) =>
    i % 2 === 1 ? (
      <span key={i} className="wp-nb">
        {part}
      </span>
    ) : (
      part
    ),
  );
}

/** Backticks mark identifiers (paths, tests, hashes, commands): mono, nothing else changes. */
export function fmt(text: string): ReactNode[] {
  return text.split(/`([^`]+)`/).map((part, i) =>
    i % 2 === 1 ? (
      <code key={i} className="wp-code">
        {part}
      </code>
    ) : (
      <span key={i}>{noBreakIds(part)}</span>
    ),
  );
}

function Mark({ mark }: { mark: ListMark }) {
  const Icon = mark === "fail" ? CircleX : mark === "add" ? Plus : Minus;
  const word = mark === "fail" ? "Failed" : mark === "add" ? "Added" : "Removed";
  return (
    <span className={`wp-mark wp-mark-${mark}`}>
      <Icon size={16} strokeWidth={1.75} aria-hidden="true" />
      <span className="wp-sr">{word}: </span>
    </span>
  );
}

function Block({ ev }: { ev: KnownEvidence }) {
  switch (ev.kind) {
    case "list":
      return (
        <section className="wp-ev">
          {ev.summary && <h3 className="wp-col-name wp-ev-head">{fmt(ev.summary)}</h3>}
          <ul className={ev.rows.some((r) => r.mark) ? "wp-rows" : "wp-rows wp-rows-plain"}>
            {ev.rows.map((r, i) => (
              <li key={i} className="wp-erow">
                <span className="wp-erow-mark">{r.mark && <Mark mark={r.mark} />}</span>
                <span className="wp-erow-main">
                  <span>{fmt(r.text)}</span>
                  {r.note && <span className={r.below ? "wp-muted wp-erow-below" : "wp-muted"}>{fmt(r.note)}</span>}
                </span>
                {(r.add || r.del) && (
                  <span className="wp-counts">
                    <span className="wp-add">{r.add}</span> <span className="wp-del">{r.del}</span>
                  </span>
                )}
              </li>
            ))}
          </ul>
        </section>
      );
    case "files":
    case "commits":
      // Rows of files and commits read as a plain list: text, the note (a commit's hash), then +n −n.
      return (
        <section className="wp-ev">
          {ev.summary && <h3 className="wp-col-name wp-ev-head">{fmt(ev.summary)}</h3>}
          <ul className="wp-rows wp-rows-plain">
            {ev.rows.map((r, i) => (
              <li key={i} className="wp-erow">
                <span className="wp-erow-main">
                  <span>{fmt(r.text)}</span>
                  {r.note && <span className="wp-muted">{ev.kind === "commits" ? <code className="wp-code">{r.note}</code> : fmt(r.note)}</span>}
                </span>
                <span className="wp-counts">
                  <span className="wp-add">{r.add}</span> <span className="wp-del">{r.del}</span>
                </span>
              </li>
            ))}
          </ul>
        </section>
      );
    case "facts":
      return (
        <section className="wp-ev">
          <dl className="wp-facts">
            {ev.rows.map((r, i) => (
              <div key={i} className="wp-fact">
                <dt>{r.k}</dt>
                <dd>{fmt(r.v)}</dd>
              </div>
            ))}
          </dl>
        </section>
      );
    case "tradeoffs":
      return (
        <section className="wp-ev wp-cols">
          {ev.cols.map((c, i) => (
            <div key={i}>
              <h3 className="wp-col-name">{c.name}</h3>
              <ul className="wp-points">
                {c.points.map((p, j) => (
                  <li key={j}>
                    <span className={p.sign === "+" ? "wp-add" : "wp-del"} aria-hidden="true">
                      {p.sign}
                    </span>
                    <span>
                      <span className="wp-sr">{p.sign === "+" ? "Pro: " : "Con: "}</span>
                      {fmt(p.text)}
                    </span>
                  </li>
                ))}
              </ul>
            </div>
          ))}
        </section>
      );
    case "compare":
      return (
        <section className="wp-ev">
          <table className="wp-compare">
            <thead>
              <tr>
                <td />
                {ev.names.map((n, i) => (
                  <th key={i} scope="col">
                    {n}
                    <span className="wp-muted wp-tag">{ev.tags[i]}</span>
                  </th>
                ))}
              </tr>
            </thead>
            <tbody>
              {ev.rows.map((r, i) => (
                <tr key={i}>
                  <th scope="row">{r.k}</th>
                  <td>{r.a}</td>
                  {r.a === r.b ? <td className="wp-muted">Same on both</td> : <td>{r.b}</td>}
                </tr>
              ))}
            </tbody>
          </table>
        </section>
      );
  }
}

/** The evidence well's content. A kind this client does not know is skipped, never an error. */
export function Evidence({ evidence }: { evidence: WaitingEvidence[] }) {
  return (
    <>
      {evidence.filter(isKnownEvidence).map((ev, i) => (
        <Block key={i} ev={ev} />
      ))}
    </>
  );
}
