import { useId, useState, type ReactNode } from "react";
import { Link, useNavigate, useParams } from "@tanstack/react-router";
import { isApiRefusal } from "../data/client";
import { employmentOf, useAgents, useDeleteAgent, useUpdateAgent, type Agent } from "../data/agents";
import { useTeams } from "../data/teams";
import { ContextRefs } from "../context/ContextRefs";
import { ScopedMemory } from "../brain/knowledge/ScopedMemory";
import { ScopedTools } from "../brain/knowledge/ScopedTools";
import {
  Button,
  ConfirmButton,
  Modal,
  Panel,
  RefusalNote,
  RelativeTime,
  Skeleton,
  StateView,
  Tip,
  toastManager,
  useDelayedLoading,
} from "../ui";
import { DAEMON_NAME } from "../copy";
import {
  AgentCard,
  AgentFields,
  Called,
  DeleteRefusal,
  Model,
  SaveRefusal,
  Tools,
  draftFromAgent,
  draftIsValid,
  holdSentence,
  invalidReason,
  requestFromDraft,
  type AgentDraft,
} from "./Agents";
import { AgentArea } from "./AgentArea";
import { LoadoutPreview } from "./LoadoutPreview";
import "./agents.css";
import "./agent-detail.css";

/**
 * One agent, on a page of its own at `/agents/$agentId`.
 *
 * It reads like a contact's profile, the way the Contacts page reads: who this is in the header (a
 * monogram, the name, what it is for), the facts about it in a panel, its prompt in another, and
 * what hangs off it (memory, tools, context, briefing) in a second column. Editing is one press
 * away, in a dialog, and is not the page: the definition is read here, changed there.
 */
export function AgentDetail() {
  const params = useParams({ strict: false }) as { agentId?: string };
  const agentId = params.agentId ?? "";
  const agents = useAgents();
  const agent = agents.data?.find((row) => row.id === agentId);
  const showSkeleton = useDelayedLoading(agents.data === undefined && !agents.isError);

  if (agent !== undefined) return <AgentPage key={agent.id} agent={agent} />;

  return (
    <>
      <DetailHeader title="Agent" />
      {showSkeleton && <Skeleton label="Reading the agent" variant="row" count={3} />}
      {agents.data === undefined && agents.isError && (
        <>
          {isApiRefusal(agents.error) ? (
            <RefusalNote refusal={agents.error} />
          ) : (
            <StateView
              kind="error"
              title={`Could not reach the ${DAEMON_NAME}`}
              detail="Nothing is known about this agent"
              action={<Button onClick={() => void agents.refetch()}>Retry</Button>}
            />
          )}
        </>
      )}
      {agents.data !== undefined && <StateView kind="empty" title="Not found" detail="No agent has that id" />}
    </>
  );
}

/** The back link, the name and whatever acts on the agent. */
function DetailHeader({
  title,
  speciality,
  avatar,
  actions,
}: {
  title: string;
  speciality?: string;
  avatar?: ReactNode;
  actions?: ReactNode;
}) {
  return (
    <header className="ui-page-header">
      <div className="ui-page-header-text">
        <Link to="/agents" className="agent-detail-back">
          ← Agents
        </Link>
        <div className="agent-detail-who">
          {avatar}
          <div className="agent-detail-who-text">
            <h1 className="ui-page-title">{title}</h1>
            {speciality === undefined ? null : (
              <p className="ui-page-headline" title={speciality}>
                {speciality}
              </p>
            )}
          </div>
        </div>
      </div>
      {actions === undefined ? null : <div className="ui-page-actions">{actions}</div>}
    </header>
  );
}

function AgentPage({ agent }: { agent: Agent }) {
  const navigate = useNavigate();
  const teams = useTeams();
  const del = useDeleteAgent();
  const employment = employmentOf(agent.id, teams.data ?? []);
  const [editing, setEditing] = useState(false);

  return (
    <>
      <DetailHeader
        title={agent.name}
        speciality={agent.speciality}
        actions={
          <>
            <Button intent="go" onClick={() => setEditing(true)} aria-haspopup="dialog">
              Edit
            </Button>
            <span className="agent-detail-delete">
              <ConfirmButton
                label="Delete"
                confirmLabel="Confirm"
                armedName={`Delete ${agent.name}`}
                sayAs={`Delete ${agent.name}`}
                variant="danger"
                disabled={del.isPending}
                onConfirm={() => del.mutate(agent.id, { onSuccess: () => void navigate({ to: "/agents" }) })}
              />
              <Tip name="What stands on this agent" tip={holdSentence(agent, employment, teams.data !== undefined)} />
            </span>
          </>
        }
      />
      {del.isError && <DeleteRefusal error={del.error} />}

      {editing && <EditAgent agent={agent} onDone={() => setEditing(false)} />}

      <div className="agent-detail-grid">
        <div className="agent-detail-hero">
          <AgentCard agent={agent} employment={employment} employmentKnown={teams.data !== undefined} hero />
        </div>
        <div className="agent-detail-main">
          <Panel title="Profile">
            <dl className="agent-detail-facts">
              <Fact label="Engine">
                <span className="agents-engine">{agent.engine}</span>
              </Fact>
              <Fact label="Model">
                <Model agent={agent} />
              </Fact>
              <Fact label="Tools">
                <Tools agent={agent} />
              </Fact>
              <Fact label="Capabilities">
                {agent.capabilities.length === 0 ? (
                  <span className="agent-detail-none">none</span>
                ) : (
                  <span className="agent-detail-capabilities">{agent.capabilities.join(", ")}</span>
                )}
              </Fact>
              <Fact label="Area">
                <AgentArea agent={agent} />
              </Fact>
              <Fact label="Id">
                <Called agent={agent} />
              </Fact>
              <Fact label="Changed">
                <span className="agents-changed">
                  <RelativeTime at={agent.updated_at} />
                </span>
              </Fact>
            </dl>
          </Panel>
          <Panel title="Prompt">
            {agent.prompt.trim() === "" ? (
              <span className="agent-detail-none">No prompt</span>
            ) : (
              <p className="agent-detail-prompt">{agent.prompt}</p>
            )}
          </Panel>
          <Panel>
            <aside className="agent-detail-sections" aria-label="Attached to this agent">
              <ScopedMemory scopeKind="agent" scopeId={agent.id} variant="section" />
              <ScopedTools ownerKind="agent" ownerId={agent.id} variant="section" />
              <ContextRefs ownerKind="agent" ownerId={agent.id} variant="section" />
              <LoadoutPreview agentId={agent.id} variant="section" />
            </aside>
          </Panel>
        </div>
      </div>
    </>
  );
}

/** One label and its value, in the label/value grammar of the Contacts identity questions. */
function Fact({ label, children }: { label: string; children: ReactNode }) {
  return (
    <div className="agent-detail-fact">
      <dt>{label}</dt>
      <dd>{children}</dd>
    </div>
  );
}

/**
 * The definition, edited in a dialog over the profile.
 *
 * Mounted only while open, so every opening starts from what the daemon holds now and a
 * half-typed change never outlives the dialog.
 */
function EditAgent({ agent, onDone }: { agent: Agent; onDone: () => void }) {
  const [draft, setDraft] = useState<AgentDraft>(() => draftFromAgent(agent));
  const update = useUpdateAgent();
  const formId = useId();
  const valid = draftIsValid(draft);
  const saved = draftFromAgent(agent);
  const dirty = JSON.stringify(draft) !== JSON.stringify(saved);
  const status = update.isPending ? "Saving…" : !valid ? invalidReason(draft) : dirty ? "Unsaved changes" : "";

  function patch(next: Partial<AgentDraft>) {
    setDraft((current) => ({ ...current, ...next }));
  }

  return (
    <Modal
      open
      onOpenChange={(open) => {
        if (!open) onDone();
      }}
      title="Edit agent"
      size="lg"
      footer={
        <>
          {status === "" ? null : (
            <span className="agents-save-status" role="status">
              {status}
            </span>
          )}
          <Button disabled={!dirty || update.isPending} onClick={() => setDraft(saved)}>
            Revert
          </Button>
          <Button
            type="submit"
            intent="go"
            form={formId}
            disabled={!valid || update.isPending}
            title="Saving reaches work that is already queued: an item reads its agent's prompt when it is dispatched, not when it was planned."
          >
            {update.isPending ? "Saving…" : "Save changes"}
          </Button>
        </>
      }
    >
      <form
        id={formId}
        className="agents-form agents-form-page"
        onSubmit={(event) => {
          event.preventDefault();
          if (!valid || update.isPending) return;
          // What shows next is what the daemon stored (trimmed, a blank model back to the engine's default).
          update.mutate(
            { id: agent.id, request: requestFromDraft(draft) },
            {
              onSuccess: (savedAgent) => {
                toastManager.add({ type: "success", title: "Agent saved", description: savedAgent.name });
                onDone();
              },
            },
          );
        }}
      >
        <AgentFields draft={draft} onChange={patch} compact />
      </form>
      {update.isError && <SaveRefusal error={update.error} />}
    </Modal>
  );
}
