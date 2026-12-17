// Mirror of the core `WaitingItem` contract (core/src/waiting/item.rs).
// Envelope: `{ v: 1, items }`. Text fields are plain text; inline code is marked with backticks.

export const WAITING_ITEMS_VERSION = 1;

export type WaitingItemType =
  | "gate_red"
  | "paths"
  | "push"
  | "question"
  | "email"
  | "login"
  | "merge"
  | "contacts"
  | "exclusion"
  | "approval"
  | "other";

export type WaitingCategory = "decisions" | "approvals" | "other";

export type WaitingQueue =
  | "decisions"
  | "approvals"
  | "teamActions"
  | "recruits"
  | "git"
  | "wheel"
  | "merges"
  | "exclusions";

/** `null` on the item means "No project". */
export interface WaitingGroup {
  key: string;
  label: string;
}

export interface WaitingLinkTarget {
  /** App route, always starts with `/`. */
  route: string;
  search?: Record<string, string | number | boolean>;
}

export interface WaitingLink {
  label: string;
  target: WaitingLinkTarget;
}

export interface WaitingImpact {
  text: string;
  blocks: boolean;
}

export interface WaitingChoice {
  id: string;
  label: string;
  /** Past tense shown once handled. */
  past: string;
  /** What pressing it does. */
  consequence: string;
  tone: "affirm" | "neutral";
  is_proposal?: boolean;
}

export interface WaitingProposal {
  choice_id: string;
  quote?: string;
  source?: { label: string; target: WaitingLinkTarget };
}

export type ListMark = "fail" | "add" | "remove";

export interface ListRow {
  mark?: ListMark;
  text: string;
  note?: string;
  below?: boolean;
  add?: string;
  del?: string;
}

/** Row of `files` and `commits`. For commits `note` is the hash. */
export interface FileRow {
  text: string;
  add: string;
  del: string;
  note?: string;
}

export interface TradeoffPoint {
  sign: "+" | "−";
  text: string;
}

export interface TradeoffCol {
  name: string;
  points: TradeoffPoint[];
}

export interface CompareRow {
  k: string;
  a: string;
  b: string;
}

export interface FactRow {
  k: string;
  v: string;
}

export type KnownEvidence =
  | { kind: "list"; summary?: string; rows: ListRow[] }
  | { kind: "files"; summary?: string; rows: FileRow[] }
  | { kind: "commits"; summary?: string; rows: FileRow[] }
  | { kind: "tradeoffs"; cols: TradeoffCol[] }
  | { kind: "compare"; names: [string, string]; tags: [string, string]; rows: CompareRow[] }
  | { kind: "facts"; rows: FactRow[] };

/** A kind this client does not know yet. Render nothing for it, never throw. */
export interface UnknownEvidence {
  kind: string;
  [key: string]: unknown;
}

export type WaitingEvidence = KnownEvidence | UnknownEvidence;

export const KNOWN_EVIDENCE_KINDS = [
  "list",
  "files",
  "commits",
  "tradeoffs",
  "compare",
  "facts",
] as const;

export function isKnownEvidence(e: WaitingEvidence): e is KnownEvidence {
  return (KNOWN_EVIDENCE_KINDS as readonly string[]).includes(e.kind);
}

export interface WaitingItem {
  /** Namespaced: dec:, prop:, vcs:, wheel:, merge:, excl:, team:, recruit:. */
  id: string;
  type: WaitingItemType;
  type_label: string;
  category: WaitingCategory;
  queue: WaitingQueue;
  group: WaitingGroup | null;
  project: string;
  source: string;
  node?: { tree_id: string; node_id: string };
  run?: { id: number };
  /** RFC 3339. */
  created_at: string;
  title: string;
  summary: string;
  question: string;
  cause: string;
  impact?: WaitingImpact;
  informational?: boolean;
  evidence: WaitingEvidence[];
  /** At most 2. */
  choices: WaitingChoice[];
  proposal?: WaitingProposal;
  answerable: boolean;
  /** Required (non-empty) when `answerable`. */
  answer_consequence?: string;
  reopenable: boolean;
  links: WaitingLink[];
}

export interface WaitingItemsEnvelope {
  v: number;
  items: WaitingItem[];
}
