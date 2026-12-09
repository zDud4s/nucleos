import { useId, useState } from "react";
import { useMutation } from "@tanstack/react-query";
import { apiFetch } from "../data/client";
import { Button, ErrorNote, Field, Quiet, Radio, SectionHead, Segmented, Tip } from "../ui";
import "./loadout-preview.css";
import { DAEMON_NAME } from "../copy";

type PreviewBox = "team" | "job_node";

/** What `POST /loadout/preview` answers: exactly what a spawn in that box would hand the agent. */
export interface LoadoutPreviewAnswer {
  agent_id: string;
  team_id: string | null;
  box: PreviewBox;
  memory: string | null;
  block: string;
  tools: { name: string; origin: "base" | "agent" | "team" }[];
  refs: {
    owner_kind: "agent" | "team";
    path: string;
    kind: string;
    note: string | null;
    state: "active" | "missing" | "refused";
  }[];
  add_dirs: string[];
}

const ORIGIN: Record<LoadoutPreviewAnswer["tools"][number]["origin"], string> = {
  base: "box base",
  agent: "approved for the agent",
  team: "approved for the team",
};

const BOXES: { value: PreviewBox; label: string }[] = [
  { value: "team", label: "Team" },
  { value: "job_node", label: "Job node" },
];

/**
 * What this agent would receive at spawn for a sample task: the memory block,
 * the effective tools with where each came from, and the context files.
 * Read-only — the núcleo resolves it the way a spawn does and records nothing.
 */
export function LoadoutPreview({ agentId, variant }: { agentId: string; variant?: "section" }) {
  const compact = variant === "section";
  const [task, setTask] = useState("");
  const [box, setBox] = useState<PreviewBox>("team");
  const boxName = useId();
  const preview = useMutation({
    mutationFn: () =>
      apiFetch<LoadoutPreviewAnswer>("/loadout/preview", {
        method: "POST",
        body: JSON.stringify({ agent_id: agentId, box, task }),
      }),
  });

  if (compact) {
    return (
      <section className="learned-group loadout-preview loadout-preview-section" aria-label="Briefing preview">
        <SectionHead
          title="Briefing"
          tip={
            <Tip
              name="About the briefing preview"
              tip={
                <span>
                  Type a task to see the memory, tools and context this agent would receive for it. Runs in picks
                  whether the preview is for a team run or a job node.
                </span>
              }
            />
          }
        />
        <form
          className="loadout-preview-line"
          onSubmit={(event) => {
            event.preventDefault();
            preview.mutate();
          }}
        >
          <Field label="Sample task" labelHidden>
            <input
              value={task}
              placeholder="Sample task"
              autoComplete="off"
              onChange={(event) => setTask(event.target.value)}
            />
          </Field>
          <span className="loadout-preview-as">
            <span className="loadout-preview-as-label">Runs in</span>
            <Segmented label="Runs in" value={box} options={BOXES} onChange={setBox} />
          </span>
          <Button type="submit" disabled={preview.isPending}>
            Preview
          </Button>
        </form>
        {preview.isError && <ErrorNote>The {DAEMON_NAME} gave no reply to the preview.</ErrorNote>}
        {preview.data !== undefined && <PreviewResult answer={preview.data} compact />}
      </section>
    );
  }

  return (
    <section className="learned-group loadout-preview" aria-label="Briefing preview">
      <h3>Briefing preview</h3>
      <form
        className="loadout-preview-form"
        onSubmit={(event) => {
          event.preventDefault();
          preview.mutate();
        }}
      >
        <Field label="Sample task">
          <textarea rows={2} value={task} onChange={(event) => setTask(event.target.value)} />
        </Field>
        <fieldset className="loadout-preview-box">
          <legend>Runs in</legend>
          {BOXES.map((option) => (
            <label key={option.value}>
              <Radio
                name={boxName}
                value={option.value}
                checked={box === option.value}
                onChange={() => setBox(option.value)}
              />
              {option.label}
            </label>
          ))}
        </fieldset>
        <Button type="submit" disabled={preview.isPending}>
          Preview
        </Button>
      </form>
      {preview.isError && <ErrorNote>The {DAEMON_NAME} gave no reply to the preview.</ErrorNote>}
      {preview.data !== undefined && <PreviewResult answer={preview.data} />}
    </section>
  );
}

function PreviewResult({ answer, compact = false }: { answer: LoadoutPreviewAnswer; compact?: boolean }) {
  const refs = (answer.refs ?? []).filter((ref) => ref.state !== "refused");
  const tools = answer.tools ?? [];
  return (
    <div className="loadout-preview-result">
      <section aria-label="Memory it would receive">
        <h4>Memory</h4>
        {answer.memory ? (
          <pre className="loadout-preview-block">{answer.memory}</pre>
        ) : (
          <Quiet compact={compact} says={compact ? "None" : "No memory would be shown for this task."} />
        )}
      </section>
      <section aria-label="Tools it would hold">
        <h4>
          Tools <span className="loadout-preview-count">{tools.length}</span>
        </h4>
        {tools.length === 0 ? (
          <Quiet compact={compact} says={compact ? "None" : "No tools: this agent would run without any."} />
        ) : (
          <ul className="loadout-preview-list">
            {tools.map((tool) => (
              <li key={tool.name}>
                <code title={tool.name}>{tool.name}</code>
                <span className="loadout-preview-muted" title={ORIGIN[tool.origin]}>
                  {ORIGIN[tool.origin]}
                </span>
              </li>
            ))}
          </ul>
        )}
      </section>
      <section aria-label="Context it would be offered">
        <h4>
          Context <span className="loadout-preview-count">{refs.length}</span>
        </h4>
        {refs.length === 0 ? (
          <Quiet compact={compact} says={compact ? "None" : "No context files would be offered."} />
        ) : (
          <ul className="loadout-preview-list">
            {refs.map((ref) => (
              <li key={`${ref.owner_kind}:${ref.path}`}>
                <code title={ref.path}>{ref.path}</code>
                <span
                  className="loadout-preview-muted"
                  title={`${ref.kind}, ${ref.owner_kind}${ref.note ? `: ${ref.note}` : ""}`}
                >
                  {ref.kind}, {ref.owner_kind}
                  {ref.note ? `: ${ref.note}` : ""}
                </span>
                {ref.state === "missing" && <span className="loadout-preview-missing">missing</span>}
              </li>
            ))}
          </ul>
        )}
      </section>
      {answer.block && (
        <details>
          <summary>Exact text appended to the prompt</summary>
          <pre className="loadout-preview-block">{answer.block}</pre>
        </details>
      )}
    </div>
  );
}
