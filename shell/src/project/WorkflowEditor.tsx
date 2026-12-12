// §spec editor-visual-de-workflows
import { useEffect, useRef, useState } from "react";
import { WorkflowCanvas } from "../canvas/WorkflowCanvas";
import { WorkflowPalette } from "../canvas/WorkflowPalette";
import {
  addNode,
  changedBodies,
  commit,
  connect,
  isDirty,
  markSaved,
  patchEdge,
  patchNode,
  redo,
  removeEdges,
  removeNodes,
  renameNode,
  setBody,
  startHistory,
  toView,
  toViewEdges,
  undo,
  type Draft,
  type NodeKindRaw,
  type NodePatch,
} from "../canvas/workflow-draft";
import { problemMaps } from "../canvas/workflow-model";
import { DAEMON_NAME } from "../copy";
import { isApiRefusal } from "../data/client";
import {
  isRevisionConflict,
  problemsFromRefusal,
  useSaveGraph,
  useValidateGraph,
  useWorkflowSource,
  type Problem,
  type WorkflowSource,
} from "../data/workflow-editor";
import { Button, ConfirmButton, ErrorNote, Modal, RefusalNote } from "../ui";
import { EdgeForm, NodeForm } from "./WorkflowEditorInspector";
import { useLeaveGuard } from "./use-leave-guard";

export interface WorkflowEditorProps {
  projectId: string;
  name: string;
  onExit: () => void;
}

/** Loads the source once, and remounts the editor when it is read again (a reload after a conflict). */
export function WorkflowEditor({ projectId, name, onExit }: WorkflowEditorProps) {
  const source = useWorkflowSource(projectId, name);
  if (source.isError) {
    return (
      <div className="flex flex-col gap-2">
        {isApiRefusal(source.error) ? (
          <RefusalNote refusal={source.error} />
        ) : (
          <ErrorNote>The {DAEMON_NAME} gave no reply about this workflow.</ErrorNote>
        )}
        <span className="self-start">
          <Button variant="quiet" onClick={onExit}>
            Close
          </Button>
        </span>
      </div>
    );
  }
  if (source.data === undefined) return <p className="text-sm text-text-faint">Reading the workflow…</p>;
  return (
    <EditorBody
      key={source.dataUpdatedAt}
      projectId={projectId}
      name={name}
      source={source.data}
      onExit={onExit}
      onReload={() => void source.refetch()}
    />
  );
}

/** Keys typed into a field are the field's, not the editor's. */
function inTextField(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) return false;
  return target.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(target.tagName);
}

/** Field edits coalesce per node and field; a type change (it clears other keys) stays its own step. */
function nodePatchKey(id: string, patch: NodePatch): string | undefined {
  const fields = Object.keys(patch);
  if (fields.length === 0 || fields.includes("type")) return undefined;
  return `node:${id}:${fields.sort().join(",")}`;
}

/** Typing in an existing `when` coalesces; switching the edge's kind (none/when/pass/fail) does not. */
function edgePatchKey(
  index: number,
  current: { when?: string },
  patch: { when?: string; verdict?: "pass" | "fail" },
): string | undefined {
  if (current.when === undefined || patch.verdict !== undefined || patch.when === undefined) return undefined;
  return `edge:${index}:when`;
}

function EditorBody({
  projectId,
  name,
  source,
  onExit,
  onReload,
}: WorkflowEditorProps & { source: WorkflowSource; onReload: () => void }) {
  const [history, setHistory] = useState(() =>
    startHistory({ graph: source.graph, bodies: source.bodies, renames: {} }),
  );
  const [revision, setRevision] = useState(source.revision);
  const [loaded, setLoaded] = useState(source.bodies);
  const [node, setNode] = useState<string | null>(null);
  const [edge, setEdge] = useState<number | null>(null);
  const [problems, setProblems] = useState<Problem[]>(source.problems);
  const [conflict, setConflict] = useState<string | null>(null);
  const [closing, setClosing] = useState(false);
  const validate = useValidateGraph();
  const save = useSaveGraph();
  const sequence = useRef(0);

  const draft = history.present;
  const dirty = isDirty(history);
  const guard = useLeaveGuard(dirty);

  /** `key` coalesces a run of edits to one field into one undo step; structural edits pass none. */
  function edit(change: (d: Draft) => Draft, key?: string) {
    setHistory((h) => commit(h, change(h.present), key));
  }

  // Validation follows the draft, debounced; an answer for an older draft is dropped.
  const first = useRef(true);
  useEffect(() => {
    if (first.current) {
      first.current = false;
      return;
    }
    const mine = ++sequence.current;
    const timer = setTimeout(() => {
      validate.mutate(
        { projectId, name, graph: draft.graph },
        {
          onSuccess: (answer) => {
            if (mine === sequence.current) setProblems(answer.errors);
          },
        },
      );
    }, 400);
    return () => clearTimeout(timer);
    // `validate` is a fresh object each render; the draft's graph is what this follows.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [draft.graph, projectId, name]);

  useEffect(() => {
    function onKey(event: KeyboardEvent) {
      if (!(event.ctrlKey || event.metaKey) || inTextField(event.target)) return;
      const key = event.key.toLowerCase();
      if (key === "z") {
        event.preventDefault();
        setHistory((h) => (event.shiftKey ? redo(h) : undo(h)));
      } else if (key === "y") {
        event.preventDefault();
        setHistory((h) => redo(h));
      }
    }
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  async function doSave() {
    setConflict(null);
    try {
      const answer = await save.mutateAsync({
        projectId,
        name,
        graph: draft.graph,
        bodies: changedBodies(draft, loaded),
        revision,
        renames: draft.renames,
      });
      setHistory((h) => markSaved(h));
      setRevision(answer.revision);
      setLoaded(draft.bodies);
      setProblems([]);
    } catch (error) {
      const found = problemsFromRefusal(error);
      if (found.length > 0) setProblems(found);
      if (isRevisionConflict(error)) {
        const theirs = (error.body as { revision?: string } | null | undefined)?.revision;
        setConflict(theirs ?? "");
      }
    }
  }

  function add(kind: NodeKindRaw) {
    const { draft: next, id } = addNode(draft, kind, node ?? undefined);
    setHistory((h) => commit(h, next));
    setNode(id);
    setEdge(null);
  }

  function leave() {
    if (dirty) setClosing(true);
    else onExit();
  }

  const maps = problemMaps(problems, draft.graph.edges.length);
  const nodeRaw = draft.graph.nodes.find((n) => n.id === node) ?? null;
  const edgeRaw = edge === null ? null : (draft.graph.edges[edge] ?? null);
  const messagesFor = (pick: (p: Problem) => boolean) => problems.filter(pick).map((p) => p.message);
  const loose = maps.general;

  return (
    <div className="flex flex-col gap-3">
      <div role="toolbar" aria-label="Editor" className="flex flex-wrap items-center gap-2">
        <WorkflowPalette onAdd={add} />
        <span className="flex-1" />
        {dirty ? <span className="text-xs text-text-muted">Unsaved</span> : null}
        <Button variant="quiet" disabled={history.past.length === 0} onClick={() => setHistory(undo)}>
          Undo
        </Button>
        <Button variant="quiet" disabled={history.future.length === 0} onClick={() => setHistory(redo)}>
          Redo
        </Button>
        <ConfirmButton
          label="Discard"
          confirmLabel="Discard the changes"
          variant="danger"
          disabled={!dirty}
          onConfirm={() => {
            setHistory((h) => startHistory(h.saved));
            setNode(null);
            setEdge(null);
          }}
        />
        <Button variant="primary" disabled={!dirty || save.isPending} onClick={() => void doSave()}>
          Save
        </Button>
        <Button variant="quiet" onClick={leave}>
          Close
        </Button>
      </div>

      {conflict === null ? null : (
        <div role="alert" className="flex flex-wrap items-center gap-2 rounded-md border border-tone-paused-border bg-tone-paused-bg p-3 text-sm">
          <span className="text-text">Changed on disk</span>
          <ConfirmButton
            label="Reload"
            confirmLabel="Drop my changes and reload"
            variant="danger"
            onConfirm={onReload}
          />
          <Button
            variant="quiet"
            onClick={() => {
              if (conflict !== "") setRevision(conflict);
              setConflict(null);
            }}
          >
            Keep editing
          </Button>
        </div>
      )}
      {save.isError && !isRevisionConflict(save.error) && problemsFromRefusal(save.error).length === 0 ? (
        isApiRefusal(save.error) ? (
          <RefusalNote refusal={save.error} />
        ) : (
          <ErrorNote>The {DAEMON_NAME} gave no reply, so nothing was saved.</ErrorNote>
        )
      ) : null}
      {loose.length === 0 ? null : (
        <ul className="flex flex-col gap-1">
          {loose.map((message) => (
            <li key={message}>
              <ErrorNote>{message}</ErrorNote>
            </li>
          ))}
        </ul>
      )}

      <div className="@container flex flex-col gap-4 @min-[60rem]:flex-row">
        <div className="min-w-0 flex-1">
          <WorkflowCanvas
            editable
            nodes={toView(draft.graph)}
            edges={toViewEdges(draft.graph)}
            selected={node}
            onSelect={(id) => {
              setNode(id);
              setEdge(null);
            }}
            problems={maps}
            selectedEdge={edge}
            onSelectEdge={(index) => {
              setEdge(index);
              if (index !== null) setNode(null);
            }}
            onConnect={(from, to) => edit((d) => connect(d, from, to))}
            onDelete={({ nodes, edges }) => {
              edit((d) => removeNodes(removeEdges(d, edges), nodes));
              setNode(null);
              setEdge(null);
            }}
          />
        </div>
        <aside
          aria-label="Node inspector"
          className="flex w-full shrink-0 flex-col gap-3 border-t border-border pt-3 @min-[60rem]:w-80 @min-[60rem]:border-t-0 @min-[60rem]:border-l @min-[60rem]:pt-0 @min-[60rem]:pl-4"
        >
          {nodeRaw !== null ? (
            <NodeForm
              key={nodeRaw.id}
              node={nodeRaw}
              body={nodeRaw.body === undefined ? undefined : (draft.bodies[nodeRaw.body] ?? "")}
              problems={messagesFor((p) => p.node === nodeRaw.id && p.edge === undefined)}
              onChange={(patch: NodePatch) => edit((d) => patchNode(d, nodeRaw.id, patch), nodePatchKey(nodeRaw.id, patch))}
              onRename={(next) => {
                const result = renameNode(draft, nodeRaw.id, next);
                if ("error" in result) return result.error;
                setHistory((h) => commit(h, result.draft));
                setNode(next.trim());
                return null;
              }}
              onBody={(text) => {
                const path = nodeRaw.body;
                if (path !== undefined) edit((d) => setBody(d, path, text), `body:${path}`);
              }}
              onRemove={() => {
                edit((d) => removeNodes(d, [nodeRaw.id]));
                setNode(null);
              }}
            />
          ) : edgeRaw !== null && edge !== null ? (
            <EdgeForm
              key={edge}
              edge={edgeRaw}
              problems={messagesFor((p) => p.edge === edge)}
              onChange={(patch) => edit((d) => patchEdge(d, edge, patch), edgePatchKey(edge, edgeRaw, patch))}
              onRemove={() => {
                edit((d) => removeEdges(d, [edge]));
                setEdge(null);
              }}
            />
          ) : (
            <p className="text-sm text-text-muted">Pick a node.</p>
          )}
        </aside>
      </div>

      <Modal
        open={closing}
        onOpenChange={setClosing}
        title="Discard changes?"
        footer={
          <>
            <Button variant="quiet" onClick={() => setClosing(false)}>
              Keep editing
            </Button>
            <Button variant="danger" onClick={onExit}>
              Discard
            </Button>
          </>
        }
      >
        <p className="text-sm text-text-muted">The unsaved changes are lost.</p>
      </Modal>
      <Modal
        open={guard.blocked}
        onOpenChange={(open) => {
          if (!open) guard.stay();
        }}
        title="Discard changes?"
        footer={
          <>
            <Button variant="quiet" onClick={guard.stay}>
              Keep editing
            </Button>
            <Button variant="danger" onClick={guard.proceed}>
              Leave
            </Button>
          </>
        }
      >
        <p className="text-sm text-text-muted">The unsaved changes are lost.</p>
      </Modal>
    </div>
  );
}
