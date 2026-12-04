// §spec atlas-classes
import { useState } from "react";
import { DAEMON_NAME } from "../copy";
import { useFileItems, type FileItems, type ItemMember } from "../data/project-map";
import { ErrorNote, Select, Skeleton } from "../ui";

/**
 * The shapes one Rust file declares, drawn as boxes: a struct lists its fields, an enum its
 * variants, a trait stands empty. Relations are the in-file references between those boxes, and
 * the `use` paths say what the file leans on. What the reader could not see is said under it.
 */
export function ClassesView({ projectId, modules }: { projectId: string; modules: string[] }) {
  const rust = modules.filter((path) => path.endsWith(".rs"));
  const [picked, setPicked] = useState<string | null>(null);
  const path = picked !== null && rust.includes(picked) ? picked : (rust[0] ?? null);
  const items = useFileItems(projectId, path);

  if (path === null) {
    return (
      <p
        className="ws-map-quiet"
        title="This project has no Rust file to draw classes from."
      >
        No Rust file
      </p>
    );
  }
  return (
    <div className="ws-map-stack">
      <label className="ws-map-pick">
        File
        <Select aria-label="File" value={path} onChange={(event) => setPicked(event.target.value)}>
          {rust.map((candidate) => (
            <option key={candidate} value={candidate}>
              {candidate}
            </option>
          ))}
        </Select>
      </label>
      {items.isError && items.data === undefined ? (
        <ErrorNote>
          The {DAEMON_NAME} could not read the items of {path}.
        </ErrorNote>
      ) : items.data === undefined ? (
        <Skeleton label={`Reading ${path}`} variant="lines" lines={3} />
      ) : (
        <Diagram file={items.data} />
      )}
    </div>
  );
}

function Diagram({ file }: { file: FileItems }) {
  const boxes = file.items.filter(
    (item) => item.container === null && (item.kind === "shape" || item.kind === "contract"),
  );
  const ids = new Set(boxes.map((box) => box.id));
  const relations = file.references.filter(
    (reference) =>
      ids.has(reference.from) && ids.has(reference.to) && reference.from !== reference.to,
  );
  const byOwner = new Map<string, ItemMember[]>();
  const uses = file.uses ?? [];
  for (const member of file.members ?? []) {
    byOwner.set(member.owner, [...(byOwner.get(member.owner) ?? []), member]);
  }
  return (
    <div className="ws-map-stack">
      {boxes.length === 0 ? (
        <p className="ws-map-quiet">This file declares no struct, enum or trait.</p>
      ) : (
        <div className="ws-map-ground ws-map-boxes">
          {boxes.map((box) => (
            <section
              key={box.id}
              aria-label={box.name}
              className="ws-map-box"
            >
              <h3 className="ws-map-box-name">
                {box.name}
                <span className="ws-map-box-kind">
                  {box.kind === "contract" ? "trait" : box.exported ? "pub" : "private"}
                </span>
              </h3>
              <ul className="ws-map-members">
                {(byOwner.get(box.id) ?? []).map((member) => (
                  <li key={`${member.name}:${member.line}`}>
                    <span>{member.name}</span>
                    {member.ty === null ? null : (
                      <span className="ws-map-faint">{member.ty}</span>
                    )}
                  </li>
                ))}
              </ul>
            </section>
          ))}
        </div>
      )}
      {relations.length === 0 ? null : (
        <section aria-label="Relations" className="ui-panel">
          <div className="ui-panel-head">
            <h3 className="ui-panel-title">Relations</h3>
            <div className="ui-panel-aside">
              <span className="ws-figure">{relations.length}</span>
            </div>
          </div>
          <ul className="ws-list">
            {relations.map((relation) => (
              <li key={`${relation.from}>${relation.to}`} className="ws-li">
                <span className="ws-li-name ws-mono">{`${relation.from} → ${relation.to}`}</span>
              </li>
            ))}
          </ul>
        </section>
      )}
      {uses.length === 0 ? null : (
        <section aria-label="Uses" className="ui-panel">
          <div className="ui-panel-head">
            <h3 className="ui-panel-title">Uses</h3>
            <div className="ui-panel-aside">
              <span className="ws-figure">{uses.length}</span>
            </div>
          </div>
          <ul className="ws-list">
            {uses.map((use) => (
              <li key={`${use.path}:${use.line}`} className="ws-li">
                <span className="ws-li-name ws-mono">{use.path}</span>
              </li>
            ))}
          </ul>
        </section>
      )}
      {file.missed.length === 0 ? null : (
        <p className="ws-map-note">
          {`Not seen by the reader: ${file.missed.join("; ")}`}
        </p>
      )}
    </div>
  );
}
