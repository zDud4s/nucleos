import { useCallback, useRef, useSyncExternalStore } from "react";
import { useMutation, useQueryClient, type QueryClient } from "@tanstack/react-query";
import type { UndoToast } from "../ui/useUndoToast";
import { apiFetch } from "./client";
import { keys } from "./keys";
import type { WaitingItem } from "./waiting-items";

// ---- local "handled" state -------------------------------------------------
//
// D1: a row leaves the list the moment the person acts, but the POST goes out only when the
// undo window closes. Between the two the id lives here, outside any component, so a page that
// unmounts (and settles its toast as expired) does not make the row flicker back.

const hidden = new Set<string>();
let snapshot: ReadonlySet<string> = new Set();
const listeners = new Set<() => void>();

function publish(): void {
  snapshot = new Set(hidden);
  for (const l of listeners) l();
}

function hide(ids: readonly string[]): void {
  for (const id of ids) hidden.add(id);
  publish();
}

function unhide(ids: readonly string[]): void {
  for (const id of ids) hidden.delete(id);
  publish();
}

function subscribe(l: () => void): () => void {
  listeners.add(l);
  return () => {
    listeners.delete(l);
  };
}

/** Ids acted on and not yet settled: the list filters them out. */
export function useLocallyHandled(): ReadonlySet<string> {
  return useSyncExternalStore(
    subscribe,
    () => snapshot,
    () => snapshot,
  );
}

/** Test seam: forget every locally handled id. */
export function resetLocallyHandled(): void {
  hidden.clear();
  publish();
}

function invalidateQueue(client: QueryClient): Promise<unknown> {
  return Promise.all([
    client.invalidateQueries({ queryKey: keys.waiting.all }),
    client.invalidateQueries({ queryKey: keys.ownerDecisions.all }),
    client.invalidateQueries({ queryKey: keys.proposals.all }),
    client.invalidateQueries({ queryKey: keys.fleet.all }),
    client.invalidateQueries({ queryKey: keys.runs.all }),
  ]);
}

// ---- deferred mutations ----------------------------------------------------

interface Deferred<I> {
  /** Ids that leave the list as soon as the person acts. */
  ids: (input: I) => string[];
  /** The one line the undo toast says. */
  message: (input: I) => string;
  post: (input: I) => Promise<unknown>;
}

function useDeferred<I>(show: UndoToast["show"], spec: Deferred<I>) {
  const client = useQueryClient();
  const specRef = useRef(spec);
  specRef.current = spec;
  const mutation = useMutation({
    mutationFn: (input: I) => specRef.current.post(input),
    retry: false,
    onError: (_e, input) => unhide(specRef.current.ids(input)),
    onSettled: async (_d, _e, input) => {
      await invalidateQueue(client);
      unhide(specRef.current.ids(input));
    },
  });
  const { mutate } = mutation;
  const commit = useCallback(
    (input: I) => {
      const ids = specRef.current.ids(input);
      hide(ids);
      show({
        message: specRef.current.message(input),
        onUndo: () => unhide(ids),
        // The only place a POST leaves: the window closed unanswered.
        onExpire: () => mutate(input),
      });
    },
    [show, mutate],
  );
  return { commit, error: mutation.error, isPending: mutation.isPending };
}

const itemPath = (id: string, verb: string) => `/waiting/items/${encodeURIComponent(id)}/${verb}`;

export interface ChooseInput {
  id: string;
  choiceId: string;
  /** The `past` of the chosen choice, for the toast. */
  past: string;
}

function postChoose(i: ChooseInput): Promise<void> {
  return apiFetch<void>(itemPath(i.id, "choose"), {
    method: "POST",
    body: JSON.stringify({ choice_id: i.choiceId }),
  });
}

/** Choose one of an item's choices; the POST goes out when the undo window closes. */
export function useChooseItem(show: UndoToast["show"]) {
  return useDeferred<ChooseInput>(show, {
    ids: (i) => [i.id],
    message: (i) => i.past,
    post: postChoose,
  });
}

export interface AnswerInput {
  id: string;
  text: string;
  title: string;
}

/** Answer in the owner's own words. */
export function useAnswerItem(show: UndoToast["show"]) {
  return useDeferred<AnswerInput>(show, {
    ids: (i) => [i.id],
    message: (i) => `Replied to ${i.title}`,
    post: (i) => apiFetch<void>(itemPath(i.id, "answer"), { method: "POST", body: JSON.stringify({ text: i.text }) }),
  });
}

export interface ReopenInput {
  id: string;
  title: string;
}

/** Reopen a handled decision (`dec:` only; the daemon answers 409 for the rest). */
export function useReopenItem(show: UndoToast["show"]) {
  return useDeferred<ReopenInput>(show, {
    ids: (i) => [i.id],
    message: (i) => `Reopened ${i.title}`,
    post: (i) => apiFetch<void>(itemPath(i.id, "reopen"), { method: "POST" }),
  });
}

/** The items that carry a proposal, with the choice it proposes. */
export function proposedChoices(items: readonly WaitingItem[]): ChooseInput[] {
  const out: ChooseInput[] = [];
  for (const item of items) {
    if (item.proposal === undefined) continue;
    const proposed = item.proposal.choice_id;
    const choice = item.choices.find((c) => c.id === proposed);
    if (choice === undefined) continue;
    out.push({ id: item.id, choiceId: choice.id, past: choice.past });
  }
  return out;
}

/**
 * The plain action approvals (`prop:`) in `items`, each with its `approve` choice: the old
 * multi-select Approve. They carry no proposal, so "Accept N" does not cover them.
 */
export function approvalChoices(items: readonly WaitingItem[]): ChooseInput[] {
  const out: ChooseInput[] = [];
  for (const item of items) {
    if (!item.id.startsWith("prop:") || item.proposal !== undefined) continue;
    const choice = item.choices.find((c) => c.id === "approve");
    if (choice !== undefined) out.push({ id: item.id, choiceId: choice.id, past: choice.past });
  }
  return out;
}

/** Accept every proposal in `items` at once: one toast, one POST per item when it closes. */
export function useAcceptProposals(show: UndoToast["show"]) {
  return useDeferred<ChooseInput[]>(show, {
    ids: (list) => list.map((i) => i.id),
    message: (list) => `Accepted ${list.length} proposal${list.length === 1 ? "" : "s"}`,
    post: async (list) => {
      const results = await Promise.allSettled(list.map(postChoose));
      const failed = results.filter((r) => r.status === "rejected").length;
      if (failed > 0) throw new Error(`${failed} of ${list.length} proposals could not be accepted`);
    },
  });
}
