import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { apiFetch } from "./client";
import { keys } from "./keys";
import { POLL } from "./poll";

/**
 * The owner decisions inbox: what parks a tree branch until somebody answers.
 *
 * Not the same table as `useMapDecisions` in `project-map.ts` -- that is the project map's
 * extraction pile. This reads `GET /decisions?status=open`.
 */

/** `"decision"` can be answered; `"notice"` (the `pending-*` ids) is information only. */
export type OwnerDecisionKind = "decision" | "notice";

export interface OwnerDecision {
  id: string;
  /** `null` on rows that do not come from a tree (origin `owner_decisions`). */
  tree_id: string | null;
  node_id: string | null;
  /** The full text, which may be a very long gate log. */
  question: string;
  /** ISO timestamp the decision was opened. */
  at: string;
  status: string;
  answer: string | null;
  kind: OwnerDecisionKind;
  /** Why the daemon marked it `obsolete`; `null` otherwise. */
  obsolete_reason?: string | null;
  /** `spec_question` or `tree_decision`; empty when the wire row does not say. */
  origin: string;
  /** Spec id for a spec question, tree id for a tree decision; empty when absent. */
  subject: string;
  /** The spec file stem of `subject`, for display; `null` when the daemon does not send one. */
  subject_title: string | null;
  /** Triage bookkeeping; `null` on a row never closed or proposed to. */
  closed_reason: string | null;
  /** `rule:<name>` or `triage`. */
  closed_by: string | null;
  closed_at: string | null;
  duplicate_of: string | null;
  citation: DecisionCitation | null;
  proposed_answer: string | null;
}

/** Where in the spec a triage answer was quoted from. */
export interface DecisionCitation {
  spec_path: string;
  section: string;
  quote: string;
}

/** The wire row: everything but `id` and `question` may be absent, and unknown fields are ignored. */
interface WireDecision {
  id: string;
  tree_id?: string | null;
  node_id?: string | null;
  question?: string | null;
  at?: string | null;
  status?: string | null;
  answer?: string | null;
  kind?: string | null;
  /** Set only when `status` is `obsolete`. */
  obsolete_reason?: string | null;
  origin?: string | null;
  subject?: string | null;
  subject_title?: string | null;
  closed_reason?: string | null;
  closed_by?: string | null;
  closed_at?: string | null;
  duplicate_of?: string | null;
  /** A JSON string on the wire. */
  citation?: string | null;
  proposed_answer?: string | null;
}

/** The citation travels as JSON text; anything that does not parse to a quote is none. */
export function parseCitation(raw: string | null | undefined): DecisionCitation | null {
  if (raw === null || raw === undefined || raw === "") return null;
  try {
    const value = JSON.parse(raw) as Partial<DecisionCitation>;
    if (typeof value.quote !== "string") return null;
    return {
      spec_path: typeof value.spec_path === "string" ? value.spec_path : "",
      section: typeof value.section === "string" ? value.section : "",
      quote: value.quote,
    };
  } catch {
    return null;
  }
}

/** A missing or unrecognised `kind` is a decision: the safe reading is the one the owner can act on. */
export function parseOwnerDecision(row: WireDecision): OwnerDecision {
  return {
    id: row.id,
    tree_id: row.tree_id ?? null,
    node_id: row.node_id ?? null,
    question: row.question ?? "",
    at: row.at ?? "",
    status: row.status ?? "open",
    answer: row.answer ?? null,
    kind: row.kind === "notice" ? "notice" : "decision",
    obsolete_reason: row.obsolete_reason ?? null,
    origin: row.origin ?? "",
    subject: row.subject ?? "",
    subject_title: row.subject_title || null,
    closed_reason: row.closed_reason ?? null,
    closed_by: row.closed_by ?? null,
    closed_at: row.closed_at ?? null,
    duplicate_of: row.duplicate_of ?? null,
    citation: parseCitation(row.citation),
    proposed_answer: row.proposed_answer ?? null,
  };
}

export function isAnswerable(decision: OwnerDecision): boolean {
  return decision.kind === "decision";
}

/** The badge count: answerable decisions only. `undefined` until the list has answered once. */
export function answerableCount(decisions: OwnerDecision[] | undefined): number | undefined {
  return decisions === undefined ? undefined : decisions.filter(isAnswerable).length;
}

export function useOwnerDecisions() {
  return useQuery({
    queryKey: keys.ownerDecisions.open,
    queryFn: async () => {
      const rows = await apiFetch<WireDecision[]>("/decisions?status=open");
      // The daemon already returns live rows only; filter again so an `obsolete` (or any
      // unknown) status is never counted or shown as waiting.
      return rows.map(parseOwnerDecision).filter((d) => d.status === "open");
    },
    refetchInterval: POLL.queue,
  });
}

/**
 * Auto-handled: closed by a rule or by triage, or answered by triage. A row closed by
 * re-extraction has no `closed_by` and is not listed.
 */
export function useAutoHandledDecisions() {
  return useQuery({
    queryKey: keys.ownerDecisions.handled,
    queryFn: async () => {
      const [closed, answered] = await Promise.all([
        apiFetch<WireDecision[]>("/decisions?status=closed"),
        apiFetch<WireDecision[]>("/decisions?status=answered&closed_by=triage"),
      ]);
      return [...closed, ...answered]
        .map(parseOwnerDecision)
        .filter((d) => d.closed_by !== null)
        .sort((a, b) => (b.closed_at ?? b.at).localeCompare(a.closed_at ?? a.at));
    },
    refetchInterval: POLL.queue,
  });
}

/** The rule whose closures the "Fechadas automaticamente" filter lists. */
export const ANSWERED_IN_SPEC = "rule:answered_in_spec";

/** Spec questions closed by the answered-in-spec rule, newest closure first. No new endpoint. */
export function useAutoClosedDecisions() {
  return useQuery({
    queryKey: keys.ownerDecisions.autoClosed,
    queryFn: async () => {
      const rows = await apiFetch<WireDecision[]>(`/decisions?closed_by=${ANSWERED_IN_SPEC}`);
      return rows
        .map(parseOwnerDecision)
        .filter((d) => d.closed_by === ANSWERED_IN_SPEC)
        .sort((a, b) => (b.closed_at ?? b.at).localeCompare(a.closed_at ?? a.at));
    },
    refetchInterval: POLL.queue,
  });
}

/** Put a closed or auto-answered decision back to open. Not retried. */
export function useReopenOwnerDecision() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (id: string) =>
      apiFetch<void>(`/decisions/${encodeURIComponent(id)}/reopen`, {
        method: "POST",
        body: JSON.stringify({ by: "shell" }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.ownerDecisions.all });
      // The reopened question is an item of the Waiting list again.
      void queryClient.invalidateQueries({ queryKey: keys.waiting.all });
    },
  });
}

export type DecisionKind = "spec" | "tree" | "ticket";
export type DecisionFamily = "blocked" | "gate" | "land" | "other";

/** `sq-` is a spec question, `ticket-` a ticket, everything else a tree decision. */
export function decisionKind(d: OwnerDecision): DecisionKind {
  if (d.id.startsWith("sq-") || d.origin === "spec_question") return "spec";
  if (d.id.startsWith("ticket-")) return "ticket";
  return "tree";
}

/** The family, read from the text: the wire carries no structured cause. */
export function decisionFamily(d: OwnerDecision): DecisionFamily {
  const text = d.question.slice(0, 600).toLowerCase();
  if (/\b(gate|vitest|tests? fail)/.test(text)) return "gate";
  if (/\b(land|merge conflict|conflict)/.test(text)) return "land";
  if (/\b(blocked|failed|waits-for|outside its declared paths|ended its run)/.test(text)) return "blocked";
  return "other";
}

/** The tree a decision belongs to: `tree_id`, else the one a `stale-park-<tree>` id carries. */
export function decisionTree(d: OwnerDecision): string {
  if (d.tree_id !== null && d.tree_id !== "") return d.tree_id;
  if (d.id.startsWith("stale-park-")) return d.id.slice("stale-park-".length);
  return d.subject !== "" ? d.subject : d.id;
}

export interface DecisionGroup {
  /** `spec:<id>` or `tree:<id>`. */
  key: string;
  kind: "spec" | "tree";
  /** What the header shows: `subject_title`, else the subject or tree id. Never part of the key. */
  name: string;
  rows: OwnerDecision[];
}

/** Group by spec (spec questions) or tree (the rest); oldest first inside a group. */
export function groupDecisions(rows: OwnerDecision[]): DecisionGroup[] {
  const groups = new Map<string, DecisionGroup>();
  for (const row of rows) {
    const isSpec = decisionKind(row) === "spec";
    const id = isSpec ? row.subject || row.id : decisionTree(row);
    const key = `${isSpec ? "spec" : "tree"}:${id}`;
    const group = groups.get(key) ?? { key, kind: isSpec ? "spec" : "tree", name: id, rows: [] };
    // Any row of the group may be the one that carries the title.
    if (row.subject_title) group.name = row.subject_title;
    group.rows.push(row);
    groups.set(key, group);
  }
  for (const group of groups.values()) group.rows.sort((a, b) => a.at.localeCompare(b.at));
  return [...groups.values()].sort((a, b) => b.rows.length - a.rows.length || a.name.localeCompare(b.name));
}

const FENCE_PARK =
  /changed files outside its declared paths \[[^\]]*\]:\s*([\s\S]+?)\.\s*Move that change to the branch that owns those paths/;

/**
 * The files a fence-park decision names after the colon, or `null` when the question is not a
 * fence park (or names no file). The wire row carries no structured list, so the text is parsed.
 */
export function fenceParkFiles(question: string): string[] | null {
  const match = FENCE_PARK.exec(question);
  if (match === null) return null;
  const files = match[1]
    .split(",")
    .map((file) => file.trim().replace(/^[`'"]+|[`'"]+$/g, ""))
    .filter((file) => file !== "");
  return files.length === 0 ? null : files;
}

export interface AnswerOwnerDecisionInput {
  id: string;
  answer: string;
  /** Files to add to the branch's declared paths; sent only when present. */
  widen_paths?: string[];
  /** Drop the branch parked on this decision instead of relaunching its node. */
  drop?: boolean;
}

export interface AcceptProposalsResult {
  accepted: number;
  skipped: number;
  failed: { id: string; reason: string }[];
}

/**
 * Accept the proposed answer of every listed decision in one request. Not retried. Invalidates on
 * failure too: the daemon may have answered some rows before the request broke.
 */
export function useAcceptProposals() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (ids: string[]) =>
      apiFetch<AcceptProposalsResult>("/decisions/accept-proposals", {
        method: "POST",
        body: JSON.stringify({ ids }),
      }),
    retry: false,
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: keys.ownerDecisions.all });
    },
  });
}

/** Answer one decision. Not retried: a refused answer does not become a different one. */
export function useAnswerOwnerDecision() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ id, answer, widen_paths, drop }: AnswerOwnerDecisionInput) =>
      apiFetch<void>(`/decisions/${encodeURIComponent(id)}`, {
        method: "POST",
        body: JSON.stringify({
          answer,
          ...(widen_paths === undefined ? {} : { widen_paths }),
          ...(drop ? { drop: true } : {}),
        }),
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.ownerDecisions.open });
    },
  });
}
