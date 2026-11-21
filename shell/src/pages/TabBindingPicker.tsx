// §spec agente-nas-abas-do-dono
import { useProjects } from "../data/system";
import { NO_PROJECT } from "../data/browser-tabs";
import {
  chooseTabProject,
  useBindable,
  useChosenProject,
  useOwnerTabActions,
  type OwnerTabRow,
} from "../data/browser-owner-agent";
import { Select, toastManager } from "../ui";

type Props = {
  tabId: string;
  url: string;
  /** The scope key of the tab: a project id, or NO_PROJECT. */
  scope: string;
  row: OwnerTabRow | undefined;
  disabled?: boolean;
};

/**
 * Binds a tab to a conversation or a tree: the project first, then one of its active
 * conversations or trees, or "None". A projectless tab can pick any project; a tab in the scope of
 * project X can only pick X.
 */
export function TabBindingPicker({ tabId, url, scope, row, disabled }: Props) {
  const projects = useProjects().data ?? [];
  const chosen = useChosenProject(tabId);
  const { bind, unbind } = useOwnerTabActions();
  const scoped = scope !== NO_PROJECT;
  const project = scoped ? scope : (row?.project ?? chosen ?? "");
  const bindable = useBindable(project, project !== "");
  const value = row?.conversation_id
    ? `c:${row.conversation_id}`
    : row?.tree_id
      ? `t:${row.tree_id}`
      : "";

  const fail = (e: unknown) =>
    toastManager.add({ type: "error", title: e instanceof Error ? e.message : String(e) });

  function pickProject(next: string) {
    if (row !== undefined) unbind.mutate(tabId, { onError: fail });
    chooseTabProject(tabId, next === "" ? null : next);
  }

  function pickSubject(next: string) {
    if (next === "") {
      unbind.mutate(tabId, { onError: fail });
      return;
    }
    bind.mutate(
      {
        tabId,
        conversationId: next.startsWith("c:") ? next.slice(2) : undefined,
        treeId: next.startsWith("t:") ? next.slice(2) : undefined,
        project,
        url,
      },
      { onError: fail },
    );
  }

  return (
    <div className="browser-binding">
      {scoped ? null : (
        <Select
          density="sm"
          mono
          aria-label="Agent project"
          value={project}
          disabled={disabled}
          onChange={(e) => pickProject(e.target.value)}
        >
          <option value="">No project</option>
          {projects.map((p) => (
            <option key={p.project_id} value={p.project_id}>
              {p.project_id}
            </option>
          ))}
        </Select>
      )}
      <Select
        density="sm"
        aria-label="Agent conversation"
        value={value}
        disabled={disabled || project === ""}
        onChange={(e) => pickSubject(e.target.value)}
      >
        <option value="">None</option>
        {(bindable.data?.conversations ?? []).map((c) => (
          <option key={c.id} value={`c:${c.id}`}>
            {c.title || "Conversation"}
          </option>
        ))}
        {(bindable.data?.trees ?? []).map((t) => (
          <option key={t.id} value={`t:${t.id}`}>
            {`Tree: ${t.title}`}
          </option>
        ))}
      </Select>
    </div>
  );
}
