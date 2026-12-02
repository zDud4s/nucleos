// §spec agente-nas-abas-do-dono
// The agent working inside the owner's own browser tabs: which tab is bound to which conversation
// or tree, who is driving it, and the site approvals the agent is waiting on.
//
// State rule: the UI shows a new state only after the daemon replied. Nothing here is optimistic:
// every mutation awaits the daemon and then refetches the tab rows, which are the only source of
// what the screen shows.
import { useSyncExternalStore } from "react";
import { invoke } from "@tauri-apps/api/core";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch } from "./client";
import { NO_PROJECT, scopeProject } from "./browser-tabs";
import { POLL } from "./poll";

/** `idle` bound and free, `leased`/`busy` the agent drives, `human` the person took it back. */
export type OwnerTabState = "idle" | "leased" | "busy" | "human";

export type OwnerTabRow = {
  tab: string;
  /** A scope key: a project id or the daemon's no-project key. */
  project: string;
  conversation_id: string | null;
  tree_id: string | null;
  title: string;
  url: string;
  site: string;
  state: OwnerTabState;
};

export type Bindable = {
  conversations: { id: string; title: string }[];
  trees: { id: string; title: string; state: string }[];
};

export type SiteApproval = {
  id: string;
  tab: string;
  conversation_id: string | null;
  tree_id: string | null;
  site: string;
  url: string;
  expires_in_secs: number;
};

export const ownerAgentKeys = {
  tabs: ["browser", "owner-tabs"] as const,
  bindable: (project: string) => ["browser", "bindable", project] as const,
  approvals: (visible: string) => ["browser", "approvals", visible] as const,
};

/** The agent is acting in the tab right now. */
export function isDriving(row: OwnerTabRow | undefined): boolean {
  return row !== undefined && (row.state === "leased" || row.state === "busy");
}

export function isBound(row: OwnerTabRow | undefined): boolean {
  return row !== undefined && (row.conversation_id !== null || row.tree_id !== null);
}

/** Every bound owner tab, polled; `rows` is empty until the daemon has answered. */
export function useOwnerTabs() {
  const query = useQuery({
    queryKey: ownerAgentKeys.tabs,
    queryFn: async () =>
      (await apiFetch<{ tabs: OwnerTabRow[] }>("/browser/embedded/tabs")).tabs,
    refetchInterval: POLL.fast,
  });
  return { rows: query.data ?? [], rowOf: (tabId: string) => query.data?.find((r) => r.tab === tabId) };
}

/** The conversations and trees a tab of scope `scope` can be bound to. */
export function useBindable(scope: string, enabled = true) {
  return useQuery({
    queryKey: ownerAgentKeys.bindable(scope),
    enabled,
    queryFn: () => {
      const project = scopeProject(scope);
      const query = project === null ? "" : `?project=${encodeURIComponent(project)}`;
      return apiFetch<Bindable>(`/browser/embedded/bindable${query}`);
    },
  });
}

export function tabBind(args: {
  tabId: string;
  conversationId?: string;
  treeId?: string;
  /** The scope key of the conversation or tree's project. */
  project: string;
  url: string;
}): Promise<void> {
  return invoke<void>("browser_tab_bind", {
    tabId: args.tabId,
    conversationId: args.conversationId ?? null,
    treeId: args.treeId ?? null,
    project: scopeProject(args.project),
    url: args.url,
  });
}

export function tabUnbind(tabId: string): Promise<void> {
  return invoke<void>("browser_tab_unbind", { tabId });
}

function tabPost(tab: string, action: "pause" | "resume"): Promise<{ tab: string; state: OwnerTabState }> {
  return apiFetch(`/browser/embedded/tabs/${encodeURIComponent(tab)}/${action}`, {
    method: "POST",
    body: JSON.stringify({}),
  });
}

/** Bind, unbind, Retomar (pause) and Devolver (resume); each refetches the rows once the daemon replied. */
export function useOwnerTabActions() {
  const client = useQueryClient();
  const settle = () => client.invalidateQueries({ queryKey: ownerAgentKeys.tabs });
  const bind = useMutation({ mutationFn: tabBind, onSuccess: settle });
  const unbind = useMutation({ mutationFn: tabUnbind, onSuccess: settle });
  const pause = useMutation({ mutationFn: (tab: string) => tabPost(tab, "pause"), onSuccess: settle });
  const resume = useMutation({ mutationFn: (tab: string) => tabPost(tab, "resume"), onSuccess: settle });
  return { bind, unbind, pause, resume };
}

/** The approvals waiting on the tabs in front; polled while there is any such tab. */
export function useApprovals(visibleTabs: string[]) {
  const key = visibleTabs.join(",");
  const client = useQueryClient();
  const query = useQuery({
    queryKey: ownerAgentKeys.approvals(key),
    enabled: visibleTabs.length > 0,
    refetchInterval: 2000,
    queryFn: async () =>
      (
        await apiFetch<{ approvals: SiteApproval[] }>(
          `/browser/embedded/approvals?visible=${encodeURIComponent(key)}`,
        )
      ).approvals,
  });
  const answer = useMutation({
    mutationFn: ({ id, allow }: { id: string; allow: boolean }) =>
      apiFetch<void>(`/browser/embedded/approvals/${encodeURIComponent(id)}`, {
        method: "POST",
        body: JSON.stringify({ allow }),
      }),
    // A 404 means it already expired or was answered elsewhere: refetch either way.
    onSettled: () => client.invalidateQueries({ queryKey: ["browser", "approvals"] }),
  });
  return { approvals: query.data ?? [], answer };
}

/** True when `scope` is the no-project scope. */
export function isNoProject(scope: string): boolean {
  return scope === NO_PROJECT;
}

// The project a projectless tab was pointed at in the picker, before any conversation exists.
// The daemon only stores bindings to a conversation or tree, so this part is client-side.
const chosen = new Map<string, string>();
const chosenListeners = new Set<() => void>();

export function chooseTabProject(tabId: string, project: string | null): void {
  if (project === null) chosen.delete(tabId);
  else chosen.set(tabId, project);
  for (const l of [...chosenListeners]) l();
}

export function useChosenProject(tabId: string | undefined): string | null {
  return useSyncExternalStore(
    (l) => {
      chosenListeners.add(l);
      return () => chosenListeners.delete(l);
    },
    () => (tabId === undefined ? null : (chosen.get(tabId) ?? null)),
  );
}

/** Test hook. */
export function resetChosenProjects(): void {
  chosen.clear();
  for (const l of [...chosenListeners]) l();
}
