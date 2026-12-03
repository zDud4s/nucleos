// §spec editor-visual-de-workflows
import { useState } from "react";
import type { NodePatch } from "../canvas/workflow-draft";
import type { RawEdge, RawNode } from "../data/workflow-editor";
import { Button, ErrorNote, Field, Segmented, Select } from "../ui";

/** Which keys belong to which node type; a type change drops the rest. */
const KEYS: Record<RawNode["type"], readonly (keyof RawNode)[]> = {
  agent: ["body", "agent", "tool", "model", "effort", "contract"],
  command: ["command", "cwd", "timeout"],
  decision: ["condition"],
  fan: ["source", "each", "concurrency", "join"],
};

const ALL_KEYS = Array.from(new Set(Object.values(KEYS).flat()));

const INPUT =
  "w-full rounded-md border border-border bg-surface-sunken px-2 py-1 font-mono text-xs text-text";

/** The patch that turns a node into another type: the new type, and every foreign key cleared. */
export function typeChangePatch(next: RawNode["type"]): NodePatch {
  const patch: NodePatch = { type: next };
  for (const key of ALL_KEYS) if (!KEYS[next].includes(key)) (patch as Record<string, undefined>)[key] = undefined;
  return patch;
}

function Problems({ messages }: { messages: readonly string[] }) {
  if (messages.length === 0) return null;
  return (
    <ul className="flex flex-col gap-1">
      {messages.map((message) => (
        <li key={message}>
          <ErrorNote>{message}</ErrorNote>
        </li>
      ))}
    </ul>
  );
}

function Text({
  label,
  value,
  onChange,
}: {
  label: string;
  value: string | undefined;
  onChange: (next: string) => void;
}) {
  return (
    <Field label={label}>
      <input className={INPUT} value={value ?? ""} spellCheck={false} onChange={(e) => onChange(e.target.value)} />
    </Field>
  );
}

export interface NodeFormProps {
  node: RawNode;
  /** The node's instructions file text, when it has one. */
  body?: string;
  problems?: readonly string[];
  onChange: (patch: NodePatch) => void;
  /** Returns the reason a rename was refused, or null once it took. */
  onRename: (next: string) => string | null;
  onBody: (text: string) => void;
  onRemove: () => void;
}

export function NodeForm({ node, body, problems = [], onChange, onRename, onBody, onRemove }: NodeFormProps) {
  const [name, setName] = useState(node.id);
  const [nameError, setNameError] = useState<string | null>(null);

  function commitName() {
    if (name === node.id) return;
    const error = onRename(name);
    setNameError(error);
    if (error !== null) setName(node.id);
  }

  return (
    <div className="flex flex-col gap-2">
      <Field label="Name">
        <input
          className={INPUT}
          value={name}
          spellCheck={false}
          onChange={(e) => setName(e.target.value)}
          onBlur={commitName}
          onKeyDown={(e) => {
            if (e.key === "Enter") {
              e.preventDefault();
              commitName();
            }
          }}
        />
      </Field>
      {nameError === null ? null : <ErrorNote>{nameError}</ErrorNote>}
      <Field label="Type">
        <Select
          mono
          value={node.type}
          onChange={(e) => onChange(typeChangePatch(e.target.value as RawNode["type"]))}
        >
          <option value="agent">agent</option>
          <option value="command">command</option>
          <option value="decision">decision</option>
          <option value="fan">fan</option>
        </Select>
      </Field>
      <Text label="Label" value={node.label} onChange={(label) => onChange({ label })} />

      {node.type === "agent" ? (
        <>
          <Text label="Agent" value={node.agent} onChange={(agent) => onChange({ agent })} />
          <Text label="Tool" value={node.tool} onChange={(tool) => onChange({ tool })} />
          <Text label="Model" value={node.model} onChange={(model) => onChange({ model })} />
          <Text label="Effort" value={node.effort} onChange={(effort) => onChange({ effort })} />
          <Text label="Contract" value={node.contract} onChange={(contract) => onChange({ contract })} />
          {node.body === undefined ? null : (
            <Field label="Instructions">
              <textarea
                className={`${INPUT} min-h-32`}
                value={body ?? ""}
                onChange={(e) => onBody(e.target.value)}
              />
            </Field>
          )}
        </>
      ) : null}
      {node.type === "command" ? (
        <>
          <Text label="Command" value={node.command} onChange={(command) => onChange({ command })} />
          <Text label="Directory" value={node.cwd} onChange={(cwd) => onChange({ cwd })} />
          <Text label="Timeout" value={node.timeout} onChange={(timeout) => onChange({ timeout })} />
        </>
      ) : null}
      {node.type === "decision" ? (
        <Text label="Condition" value={node.condition} onChange={(condition) => onChange({ condition })} />
      ) : null}
      {node.type === "fan" ? (
        <>
          <Text label="Source" value={node.source} onChange={(source) => onChange({ source })} />
          <Text
            label="Each"
            value={(node.each ?? []).join(", ")}
            onChange={(text) =>
              onChange({
                each: text
                  .split(",")
                  .map((part) => part.trim())
                  .filter((part) => part !== ""),
              })
            }
          />
          <Field label="Concurrency">
            <input
              type="number"
              min={1}
              className={INPUT}
              value={node.concurrency ?? ""}
              onChange={(e) => {
                const n = Number.parseInt(e.target.value, 10);
                onChange({ concurrency: Number.isFinite(n) && n > 0 ? n : undefined });
              }}
            />
          </Field>
          <Text label="Join" value={node.join} onChange={(join) => onChange({ join })} />
        </>
      ) : null}

      <Problems messages={problems} />
      <span className="self-start">
        <Button variant="quiet" onClick={onRemove}>
          Remove node
        </Button>
      </span>
    </div>
  );
}

type Condition = "none" | "when" | "pass" | "fail";

function conditionOf(edge: RawEdge): Condition {
  if (edge.when !== undefined && edge.when !== "") return "when";
  return edge.verdict ?? "none";
}

export interface EdgeFormProps {
  edge: RawEdge;
  problems?: readonly string[];
  onChange: (patch: { when?: string; verdict?: "pass" | "fail" }) => void;
  onRemove: () => void;
}

export function EdgeForm({ edge, problems = [], onChange, onRemove }: EdgeFormProps) {
  // "When" with nothing typed yet has no trace in the edge, so the choice is kept here.
  const [picked, setPicked] = useState<Condition>(conditionOf(edge));
  const mode = picked === "when" || conditionOf(edge) === "when" ? "when" : conditionOf(edge);

  function choose(next: Condition) {
    setPicked(next);
    if (next === "none") onChange({ when: undefined, verdict: undefined });
    else if (next === "when") onChange({ when: edge.when ?? "", verdict: undefined });
    else onChange({ when: undefined, verdict: next });
  }

  return (
    <div className="flex flex-col gap-2">
      <p className="font-mono text-xs text-text">
        {edge.from} → {edge.to}
      </p>
      <Segmented<Condition>
        label="Condition"
        value={mode}
        options={[
          { value: "none", label: "None" },
          { value: "when", label: "When" },
          { value: "pass", label: "Pass" },
          { value: "fail", label: "Fail" },
        ]}
        onChange={choose}
      />
      {mode === "when" ? (
        <Field label="When">
          <input
            className={INPUT}
            value={edge.when ?? ""}
            spellCheck={false}
            onChange={(e) => onChange({ when: e.target.value, verdict: undefined })}
          />
        </Field>
      ) : null}
      <Problems messages={problems} />
      <span className="self-start">
        <Button variant="quiet" onClick={onRemove}>
          Remove edge
        </Button>
      </span>
    </div>
  );
}
