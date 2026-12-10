import {
  keepPreviousData,
  useMutation,
  useQueries,
  useQuery,
  useQueryClient,
  type QueryClient,
} from "@tanstack/react-query";
import { useEffect, useMemo, useState } from "react";
import {
  anyTurnLive,
  merge,
  settledWatermark,
  turnFromRow,
  type AssistantTurnRow,
  type Brain,
  type ToolCall,
  type Turn,
} from "../lib/turns";
import { apiFetch, apiText, withIdempotencyKey, type IdempotentCall } from "./client";
import {
  chatFetch,
  chatKey,
  chatMachineOf,
  groupIdOn,
  machineKey,
  mergeChats,
  mergeGroups,
  rememberChatMachine,
  useChatLinks,
  type ChatRow,
  type GroupIds,
  type MergedGroup,
} from "./chatMachines";
import { keys as baseKeys } from "./keys";
import { useMachines, type MachineId } from "./machines";
import { backoffDelay } from "./liveRecords";
import { streamLiveTurn } from "./liveStream";
import { POLL, backgroundCadence } from "./poll";

/**
 * The cache keys of everything scoped to one chat go through the machine that chat lives on
 * (`withMachine`), so the same id on two machines never shares an entry. For a chat on this
 * machine the key is the historical one. Shadowing `keys` here makes every use in this file agree.
 */
const keys = {
  ...baseKeys,
  chats: {
    ...baseKeys.chats,
    detail: (chatId: string) => chatKey(baseKeys.chats.detail(chatId), chatId),
    project: (chatId: string) => chatKey(baseKeys.chats.project(chatId), chatId),
    tasks: (chatId: string) => chatKey(baseKeys.chats.tasks(chatId), chatId),
    diff: (chatId: string) => chatKey(baseKeys.chats.diff(chatId), chatId),
  },
};

/** Refresh every machine's chat-list cache without sweeping chat detail records. */
function invalidateChatLists(queryClient: QueryClient): Promise<void> {
  return Promise.all([
    queryClient.invalidateQueries({ queryKey: keys.chats.all, exact: true }),
    queryClient.invalidateQueries({ queryKey: keys.chats.archived, exact: true }),
    queryClient.invalidateQueries({
      predicate: (query) =>
        (query.queryKey.length === 2 && query.queryKey[1] === "chats") ||
        (query.queryKey.length === 3 && query.queryKey[1] === "chats" && query.queryKey[2] === "archived"),
    }),
  ]).then(() => undefined);
}

/**
 * Chats, as hooks: the list, one conversation's transcript, and the writes a person can make.
 *
 * Shapes mirror `core/src/chats.rs`, `core/src/sessions.rs` and the `/assistant` routes in
 * `core/src/http.rs`. The pure decisions about a turn (merging, marking, counting) live in
 * `lib/turns.ts`; this file is the seam between those and the daemon.
 */

export type { Brain, ToolCall, Turn };

/**
 * One helper a conversation may hand work to, as the daemon stores and the CLI takes it.
 *
 * `description` is not documentation — it is the whole of what the answering model reads to decide
 * whether to delegate at all, so a helper without a real one is defined, listed, and never used.
 * `prompt` is the instructions that helper runs under.
 */
export interface Subagent {
  /** What the model calls it by. Letters, digits, `-` and `_`; never leading `-`. */
  name: string;
  /** What it is for, in the answering model's words. This is what makes it get used. */
  description: string;
  /** The system prompt it runs under. */
  prompt: string;
  /** Which tools it may call, or null/absent to inherit the conversation's whole surface. */
  tools?: string[] | null;
  /** Which model answers as this helper, or null/absent to inherit the conversation's. */
  model?: string | null;
  /** How hard it is asked to think, or null/absent for its model's own default. */
  effort?: string | null;
}

/** One row of the list — `ChatSummary`, archived excluded, most recently active first. */
export interface ChatSummary {
  chat_id: string;
  title: string | null;
  brain: Brain;
  /**
   * Which model answers this conversation, or null when it follows the daemon's
   * configured one.
   *
   * Null is *unpinned* (follows the config after edits), not "unknown". The picker shows it by
   * name, because an empty selection reads as broken.
   */
  model: string | null;
  /** How hard it is asked to think, or null for the CLI's own default. */
  effort: string | null;
  /** Who answers when the chosen model is unavailable, comma-separated, or null for nobody. */
  fallback_model: string | null;
  /**
   * Directories this conversation's tools may reach beyond its own.
   *
   * A list, not the JSON that stores it: the daemon parses the column before sending it, so an
   * unreadable one arrives as `[]` rather than as a string the window has to guess about.
   */
  extra_dirs: string[];
  /**
   * The most one TURN may spend, in dollars, or null for no ceiling.
   *
   * Per turn, not per conversation: the CLI's flag bounds one invocation and the daemon spawns one
   * per turn. The copy must say so.
   */
  turn_budget_usd: number | null;
  /**
   * The helpers this conversation may hand work to, added to any the CLI finds in the project.
   *
   * A list, not the object that stores it — the daemon parses the column before sending it, for the
   * same reason `extra_dirs` is parsed there. Ordered by name, so opening this twice cannot show
   * two different orders.
   */
  agents: Subagent[];
  /** Standing instructions appended to this conversation's system prompt, or null. */
  system_prompt: string | null;
  /**
   * Built-in tools this conversation may not reach for.
   *
   * A denial list, never an allow list: the CLI's allow-listing flag GRANTS permission rather than
   * restricting, so everything here can only take something away.
   */
  denied_tools: string[];
  /**
   * The turn this conversation was told to forget everything before, or null.
   *
   * The transcript draws a mark there. The turns above it are still listed and still cost what they
   * cost — clearing decides what the MODEL is shown, not what happened.
   */
  cleared_after_run_id: number | null;
  /**
   * The context window this conversation runs in, or null for the daemon's default.
   *
   * Not the same across conversations: one picked up from the editor is given a
   * window wide enough to hold what it inherited.
   */
  context_window: number | null;
  /** The machine this copy was moved to; a present value makes this origin read-only. */
  moved_to?: string | null;
  /** Whether the conversation compacts itself past the soft limit. Absent from an older daemon: off. */
  auto_compact?: boolean;
  /** The engine reports no context reading, so it cannot compact itself. Absent from an older daemon: it can. */
  cannot_auto_compact?: boolean;
  created_at: string;
  /** Set only when this conversation continues a session had somewhere else. */
  cwd: string | null;
  /**
   * Which conversation had in the editor this one was picked up from, or null when it
   * was opened here.
   *
   * What the window reads the old conversation back by. Not the session the next turn
   * resumes — the daemon replaces that one the first time a context rotates, and this
   * never moves.
   */
  ide_session_id: string | null;
  first_message: string | null;
  last_activity: string | null;
  /** Answers landed since this conversation was last opened. */
  waiting: number;
  /**
   * How many of those another conversation put there. A subset of `waiting`, never a separate
   * axis. Optional: an older daemon omits it, which reads as zero.
   */
  relayed_waiting?: number;
  /**
   * How many departments have said something here since this conversation was
   * last opened.
   *
   * Its own axis and NOT a subset of `waiting` (unlike `relayed_waiting`): a notice is not a turn.
   * Optional: an older daemon omits it, which reads as zero.
   */
  notices_waiting?: number;
  /** A turn is running in this conversation right now. Absent on an older daemon. */
  working?: boolean;
  /** The last settled turn ended by asking the user a question (AskUserQuestion). */
  asked_question?: boolean;
  /** Tool approvals waiting on the user in this conversation. */
  pending_asks?: number;
  /** Derived by the daemon; precedence needs_input > working > unread > idle. */
  activity?: "needs_input" | "working" | "unread" | "idle";
  /** The user group this conversation sits in, or null/absent when ungrouped. */
  group_id?: number | null;
  /** Set on archived conversations only. */
  archived_at?: string | null;
}

/** `GET /assistant/chats/{chat_id}/transfer/preview`. */
export interface ChatTransferPreview {
  will_stop: string[];
  left_behind: string[];
  running: boolean;
  target_ok: boolean;
  target_problem: string | null;
  /** Who holds the chat's project, when the registry knows it. */
  project_holder?: { project_uid: string; machine_id: string; name: string } | null;
}

/** `POST /assistant/chats/{chat_id}/transfer/begin`. */
export interface ChatTransferBegun {
  cut_turn: number | null;
  queued: number;
}

/** The allow-listed package sent unchanged from the origin to the destination. */
export interface ChatTransferPackage {
  transfer_id: string;
  chat_id: string;
  chat: { title: string | null; brain: string; created_at: string; model: string | null; effort: string | null; plan_only: boolean };
  session: { session_id: string; data: string } | null;
  code: {
    project_id: string;
    commit: string;
    branch: string | null;
    bundle: string;
    diff: string;
    files: { path: string; data: string }[];
    left_behind: string[];
  } | null;
  queue: { text: string; model_text: string | null; origin: string | null; images: string | null }[];
  parked: { tool: string; detail: string | null }[];
  interrupted: boolean;
}

/** `POST /assistant/chats/import?transfer_id=`. */
export interface ChatTransferImport {
  already: boolean;
  chat_id?: string;
  cwd?: string | null;
  queued?: number;
}

/**
 * Where a conversation runs, and whether that gives its turns tools.
 *
 * Two facts and not one, because a directory alone is not enough: the daemon grants tools on a
 * directory whose classifier hook is wired, and every fresh worktree lacks one. A window that read
 * only `cwd` would say "this conversation has a project" about one that still cannot open a file.
 */
export interface ChatProject {
  cwd: string | null;
  tools: boolean;
  /**
   * The session a terminal standing in `cwd` could carry this conversation on in
   * (`claude --resume <this>`), or `null` when the daemon itself would not resume it.
   */
  session: string | null;
  /**
   * What this conversation may do without being asked.
   */
  permission_mode: PermissionMode;
  /**
   * Whether `cwd` is a worktree of a project with a pinned workflow bundle that was never
   * materialized into it. Optional: an older daemon omits it, and that reads as false.
   */
  workflow_missing?: boolean;
}

/**
 * The six rungs a conversation can stand on, spelled as the daemon spells them.
 *
 * `manual` asks before anything changes; `accept_edits` adds the edits;
 * `plan` answers with a plan; `auto` runs what the rules allow and asks about
 * the rest; `dont_ask` runs exactly what `auto` runs and refuses that same rest
 * instead of asking about it; `bypass` asks about nothing but a delete inside
 * the project.
 */
export type PermissionMode =
  | "manual"
  | "accept_edits"
  | "plan"
  | "auto"
  | "dont_ask"
  | "bypass";

/** A conversation already had in the IDE that this daemon could continue. */
export interface IdeSession {
  session_id: string;
  cwd: string;
  title: string | null;
  last_activity: string;
  /**
   * Whether continuing this session would give the model the project's tools.
   *
   * False means its directory has no classifier hook, so a conversation continued there runs on
   * the NucleOS MCP server alone (no file reads, edits or commands). The daemon asks the same
   * function the turn asks. `useWireIdeSessionTools` turns a false into a true.
   */
  tools: boolean;
}

/**
 * A turn part way through: what it has written, and what it is doing.
 *
 * Distilled by the daemon, not this window: the CLI's stream format is not ours and changes, so
 * `runner.rs` reads it and what arrives here is words.
 */
export interface LiveTurn {
  /** The answer so far. Empty means nothing has been written yet. */
  text: string;
  /** The tool running right now, or null when the model is writing. */
  doing: string | null;
  /** What it has run so far, oldest first. */
  did: ToolCall[];
  /**
   * What it has thought so far — and empty on every stream so far. See
   * `AssistantTurnRow.thought`: the CLI withholds the words.
   */
  thought: string[];
  /** Roughly how many tokens it has spent thinking, or null if it has not. */
  thought_tokens: number | null;
}

/** One thing said in a conversation had in the editor. */
export interface Said {
  /** Whether the owner typed it. The model answered everything else. */
  by_owner: boolean;
  text: string;
  /**
   * Whether this is a note ABOUT the conversation rather than a line OF it.
   *
   * Set when a subagent worked here and its rows were dropped. Drawn as a note, never a bubble:
   * a bubble would attribute words to somebody who did not say them.
   */
  aside: boolean;
}

/**
 * What was said in an editor session, and whether that is all of it.
 *
 * `cut` matters: the daemon reads these files from the recent end under two ceilings, so without
 * it a cut transcript looks like the whole conversation.
 */
export interface Conversation {
  said: Said[];
  cut: boolean;
  /**
   * Roughly how many tokens continuing this session would carry, or null when
   * the file could not be read. Rough by tens of percent and named so — what it
   * has to be right about is the order of magnitude.
   */
  context_estimate: number | null;
  /**
   * The largest context this daemon can pick up whole, in tokens.
   *
   * The largest window a model has, less the CLI's compaction headroom. Past it there is nothing
   * to resume INTO, and the conversation is handed its last few exchanges instead.
   */
  largest_window: number;
}

/**
 * One exchange a conversation was handed: what was asked, and what was answered.
 *
 * A pair rather than two `Said`s, because that is the unit the daemon carries — an unanswered
 * question is not part of a tail, and a tuple is the shape that cannot hold half of one.
 */
export type Exchange = [string, string];

/**
 * A conversation as it is read back: its turns, and whatever it was handed before the first one.
 *
 * `handed` is non-empty only where a session picked up from the editor was too large to resume: the
 * daemon started a fresh context and put the verbatim tail of the old one in front of it. It lets
 * the window say how much of the old conversation the model actually has.
 */
export interface Transcript {
  /**
   * Set once the chat's current session has called a tool that reads third-party text. A
   * non-blocking notice; absent from an older daemon.
   */
  untrusted_first_call?: { tool: string } | null;
  handed: Exchange[];
  turns: Turn[];
  /**
   * Whether there are turns older than the oldest one in `turns`.
   *
   * A conversation is read from its recent end and cut at a hundred turns; `useOlderTurns` acts on
   * this. It is about what the PAGE holds, not the last read: see the note in `useChatTranscript`.
   */
  more: boolean;
  /**
   * What was said to this conversation while it was busy and has not been sent
   * yet, oldest first, each with the name it can be taken back by.
   *
   * Not turns and never drawn as ones: nothing has run or been billed. They leave this list by
   * becoming turns, on their own.
   */
  queued: Waiting[];
  /**
   * What this conversation is waiting to be allowed to do, which is nearly
   * always nothing.
   *
   * A turn is HELD while one of these stands (the CLI is sitting on a hook call). It travels on
   * the transcript because that polls at a turn's own speed while a turn is live, which is when
   * one appears.
   */
  asks: Ask[];
  /**
   * What departments said in this conversation, oldest first. Empty for almost
   * every chat.
   *
   * Kept beside `turns` because a notice is not a turn (nothing asked, ran or spent). The page
   * interleaves the two by `created_at`.
   */
  notices: ChatNotice[];
}

/**
 * One thing a department said in a conversation, shown and never answered.
 *
 * `from_agent_id` is the department member that said it and `team_run_id` the piece of work it
 * belongs to. Both are drawn.
 */
export interface ChatNotice {
  id: number;
  chat_id: string;
  team_run_id: string;
  from_agent_id: string;
  from_run_id: number;
  body: string;
  created_at: string;
  /** Who is speaking. Absent means a department, which is what every notice was before this. */
  kind?: "department" | "restart" | "untrusted" | "compaction";
}

/**
 * One tool call this conversation is being held on.
 *
 * `detail` is the one argument worth showing beside the name — a command, a
 * path — and deliberately not the whole input: a `Write` carries the file it is
 * writing, and a window that printed that argument would print the file.
 */
export interface Ask {
  id: string;
  tool: string;
  detail: string | null;
}

/**
 * One message waiting to be said, and the name it can be taken back by.
 *
 * An id and not a position: the daemon sends the front of the queue while a person looks at it,
 * so a position would take back a message nobody pointed at.
 */
export interface Waiting {
  id: number;
  text: string;
}

/** One name a conversation offers for an `@`, relative to its own directory. */
export interface Mention {
  /** Relative to the conversation's directory, forward-slashed. This is what goes in the message. */
  path: string;
  /** The last component, which is what is being typed at. */
  name: string;
  is_dir: boolean;
}

/** What a conversation offers for an `@`, and whether it had anywhere to look. */
export interface Mentions {
  /**
   * False when this conversation has no working directory, or its directory is gone.
   *
   * Tells "nothing matches" apart from "nowhere to look", which an empty list cannot.
   */
  rooted: boolean;
  hits: Mention[];
  /** True when a ceiling cut the list, so the window never implies the file is simply not there. */
  truncated: boolean;
}

/** A picture on its way out: base64, with what the browser said it is. */
export interface Attachment {
  media_type: string;
  data: string;
}

/** Where a command came from, which is the only thing explaining two of the same name. */
export type CommandSource = "builtin" | "project" | "personal" | "plugin";

/** One slash command a conversation can run. */
export interface Command {
  /** What is typed after the slash: `name`, `dir:name`, or `plugin:name`. */
  name: string;
  description: string | null;
  /** What the command expects after its name, when its file says. */
  hint: string | null;
  source: CommandSource;
  /** A command file or a skill; older daemons omit it, which reads as a command. */
  kind?: "command" | "skill";
  /** Other names that run the same thing. */
  aliases?: string[];
}

/** A card the daemon answers a slash command with. */
export interface CommandCard {
  kind:
    | "help"
    | "help_entry"
    | "notice"
    | "context"
    | "cost"
    | "effort"
    | "dirs"
    | "budget"
    | "mcp"
    | "mcp_import"
    | (string & {});
  data: unknown;
}

/** The shell control a slash command asks the window to open. */
export type CommandControl = "model_menu" | "permission_menu" | "project_picker";

/** What `POST /assistant/chats/{id}/command` answers with on a 200. */
export type CommandResult =
  | { kind: "card"; card: CommandCard }
  | { kind: "prompt"; turn_id?: number; queued?: boolean }
  | { kind: "open"; control: CommandControl | (string & {}) };

/** The body of a refused slash command (`ApiRefusal.body`). */
export interface CommandRefusal {
  error?: string;
  detail?: string;
  suggestions?: string[];
  usage?: string;
}

/** Whether a cached list item is a conversation row (the `chats` keys hold many shapes). */
function isChatSummary(item: unknown): item is ChatSummary {
  return typeof item === "object" && item !== null && "chat_id" in item;
}

/** What `PATCH /assistant/chats/{chat_id}` accepts. Any field, or several. */
export interface ChatPatch {
  chatId: string;
  title?: string;
  brain?: Brain;
  /**
   * A choice id, or `null` to unpin and follow the configured model again.
   *
   * Load-bearing: `undefined` is dropped by `JSON.stringify` and read as "leave this alone", while
   * an explicit `null` is sent and read as the unpin. `null` for "don't touch" resets the choice.
   */
  model?: string | null;
  effort?: string | null;
  /** Choice ids in the order to try them. `null` or `[]` clears it. */
  fallback_model?: string[] | null;
  /** Absolute paths. `null` or `[]` clears them. */
  extra_dirs?: string[] | null;
  /** Dollars, per turn. `null` clears the ceiling. */
  turn_budget_usd?: number | null;
  /**
   * The WHOLE set of helpers, not one added or removed. `null` or `[]` clears them.
   *
   * Sending the whole set makes two windows saving at once simple: the last writer wins.
   */
  agents?: Subagent[] | null;
  /** Appended to the system prompt, never substituted for it. `null` or blank clears it. */
  system_prompt?: string | null;
  /** Built-in tool names. `null` or `[]` clears the denials. */
  denied_tools?: string[] | null;
}

/** One row of the model picker, as the daemon offers it. */
export interface ModelChoice {
  /** What travels back on a PATCH, and what the daemon passes to `--model`. */
  id: string;
  /** What to show. Not the same string as `id`: `sonnet` is what the CLI takes. */
  label: string;
  /** Which route answers it. Carried so picking a model cannot leave the two disagreeing. */
  brain: Brain;
  /**
   * The effort levels THIS model takes, weakest first. Empty means it has no dial.
   *
   * Per model, because they differ (`gpt-5.6-terra` takes an `ultra` that `gpt-5.5` does not); a
   * shared list would offer levels that die at spawn.
   */
  efforts: string[];
  /** Which agent CLI runs it. Absent means the Claude CLI. */
  runner?: string | null;
  /**
   * Whether this model declares tool calling. Absent or `null` means nobody has asked.
   *
   * Three states: `false` is worth a warning, absent is the ordinary state of every choice the
   * daemon never introspects. Treating absent as `false` would mark almost the whole menu.
   */
  tools?: boolean | null;
  /**
   * Whether this machine has this LOCAL model pulled. Absent or `null` for every route but `local`.
   * Unlike `tools`, `false` is not a warning but an actionable state (the model can be downloaded).
   */
  installed?: boolean | null;
}

/** A user-made group of conversations — `GET /assistant/chat-groups`. */
export interface ChatGroup {
  id: number;
  name: string;
  position: number;
  created_at: string;
}

/** One provider/family block of the model picker, newest model first. */
export interface ModelGroup {
  provider: string;
  family: string;
  /** "Claude · Opus" */
  label: string;
  models: ModelChoice[];
}

/** `GET /assistant/models/groups`. */
export interface ModelGroups {
  groups: ModelGroup[];
  /** Where the list came from: `live` (a vendor API, with a key), `keyless` (the Codex CLI's
   * cache or models.dev) or `fallback` (the versioned built-in list). */
  source: string;
  /** Per vendor (`anthropic`, `openai`): `api`, `codex-cache`, `models.dev` or `fallback`.
   * Absent from an older daemon. */
  sources?: Record<string, string>;
  catalogue_version: string;
  fetched_at: string | null;
}

/** `GET /assistant/models` — the menu, and what an unpinned conversation runs on. */
export interface AssistantModels {
  choices: ModelChoice[];
  /** The model a conversation with none pinned uses, so that state can be named. */
  configured: string;
  /** The product name of `configured`. Absent on an older daemon. */
  configured_label?: string;
  /**
   * Every level any model on the menu takes, weakest first.
   *
   * The union, and only for the front door before a model has been picked. Once one is chosen its
   * own `efforts` is what the picker draws.
   */
  efforts: string[];
  /**
   * Why `nucleos-models.yaml` is not the file in force: it would not parse, so the daemon is
   * serving the last good copy (`last_good`) or the built-in catalogue (`defaults`). `null` when
   * the file is fine or absent; absent from an older daemon.
   */
  config_problem?: ModelsConfigProblem | null;
}

/** `config_problem` of `GET /assistant/models`. */
export interface ModelsConfigProblem {
  path: string;
  error: string;
  using: "last_good" | "defaults";
}

/* ------------------------------------------------------------------ reads -- */

/**
 * The conversation list.
 *
 * Polled at the fast cadence **in the background**, unlike most lists: it is also the sidebar's
 * unread badge, which must keep counting when the window loses focus. `keepPreviousData` stops the
 * list flickering on every refetch.
 */
export function useChats() {
  return useQuery({
    queryKey: keys.chats.all,
    queryFn: () => apiFetch<ChatSummary[]>("/assistant/chats"),
    refetchInterval: backgroundCadence(POLL.fast),
    refetchIntervalInBackground: true,
    placeholderData: keepPreviousData,
  });
}

function transferPath(chatId: string, step: "preview" | "begin" | "package" | "finish" | "abort"): string {
  return `/assistant/chats/${encodeURIComponent(chatId)}/transfer/${step}`;
}

/** Read what a move would stop and leave behind before anything is frozen. */
export async function previewChatTransfer(chatId: string, machine: MachineId = chatMachineOf(chatId)): Promise<ChatTransferPreview> {
  return await apiFetch<ChatTransferPreview>(transferPath(chatId, "preview"), undefined, machine);
}

/** Freeze the origin, waiting for the live turn or cutting it as chosen. */
export async function beginChatTransfer(chatId: string, body: { when: "after_turn" | "now"; transfer_id: string }, machine: MachineId = chatMachineOf(chatId)): Promise<ChatTransferBegun> {
  return await apiFetch<ChatTransferBegun>(transferPath(chatId, "begin"), { method: "POST", body: JSON.stringify(body) }, machine);
}

/** Get the frozen origin's package without changing any of its JSON fields. */
export async function packageChatTransfer(chatId: string, transferId: string, machine: MachineId = chatMachineOf(chatId)): Promise<ChatTransferPackage> {
  return await apiFetch<ChatTransferPackage>(`${transferPath(chatId, "package")}?transfer_id=${encodeURIComponent(transferId)}`, undefined, machine);
}

/** Import the package exactly as it arrived from the origin. */
export async function importChatTransfer(transferId: string, packageBody: ChatTransferPackage, machine: MachineId): Promise<ChatTransferImport> {
  return await apiFetch<ChatTransferImport>(`/assistant/chats/import?transfer_id=${encodeURIComponent(transferId)}`, { method: "POST", body: JSON.stringify(packageBody) }, machine);
}

/** Mark the destination live after its import has succeeded. */
export async function finishChatTransfer(chatId: string, body: { transfer_id: string; to: string; to_name?: string; to_machine_id?: string }, machine: MachineId = chatMachineOf(chatId)): Promise<void> {
  await apiFetch<void>(transferPath(chatId, "finish"), { method: "POST", body: JSON.stringify(body) }, machine);
}

/** Unfreeze an origin after a cancelled or failed move. This route does not require step-up. */
export async function abortChatTransfer(chatId: string, transferId: string, machine: MachineId = chatMachineOf(chatId)): Promise<void> {
  await apiFetch<void>(transferPath(chatId, "abort"), { method: "POST", body: JSON.stringify({ transfer_id: transferId }) }, machine);
}

/**
 * The list across every machine this device can reach: this machine's own list (unchanged, so every
 * existing consumer of `useChats` keeps working) merged with each paired machine's. A machine that
 * does not answer keeps its last rows, marked unreachable, and the others carry on. Also records
 * which machine each remote chat lives on, so opening one after a reload reaches the right machine.
 */
export function useAllChats() {
  const machines = useMachines();
  const here = useChats();
  const others = machines.filter((machine) => machine.id !== "here");
  const remote = useQueries({
    queries: others.map((machine) => ({
      queryKey: machineKey(keys.chats.all, machine.id),
      queryFn: () => apiFetch<ChatSummary[]>("/assistant/chats", undefined, machine.id),
      refetchInterval: backgroundCadence(POLL.fast),
      refetchIntervalInBackground: true,
      placeholderData: keepPreviousData,
    })),
  });
  const signature = remote
    .map((result, index) => `${others[index].id}:${result.dataUpdatedAt}:${result.isError}`)
    .join("|");
  const named = others.length > 0;
  const data = useMemo((): ChatRow[] | undefined => {
    const sources = [
      { machine: "here", name: "This device", chats: here.data, failed: here.isError },
      ...others.map((machine, index) => ({
        machine: machine.id,
        name: machine.name,
        chats: remote[index].data,
        failed: remote[index].isError,
      })),
    ].map((source) => (named ? source : { ...source, name: undefined }));
    if (sources.every((source) => source.chats === undefined)) return undefined;
    return mergeChats(sources);
    // `signature` stands for the remote results: the array itself is new on every render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [here.data, here.isError, signature, named]);
  useEffect(() => {
    others.forEach((machine, index) => {
      const chats = remote[index].data;
      if (chats !== undefined)
        rememberChatMachine(
          chats.filter((chat) => chat.moved_to == null).map((chat) => chat.chat_id),
          machine.id,
        );
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [signature]);
  // Rows that only point at a copy elsewhere, kept apart from `data` so the lists never draw them.
  // A chat with a live copy on some machine is not "moved" from the point of view of anyone opening it.
  const moved = useMemo((): Map<string, string> => {
    const live = new Set((data ?? []).map((row) => row.chat_id));
    const pointers = new Map<string, string>();
    for (const chats of [here.data, ...remote.map((result) => result.data)]) {
      for (const chat of chats ?? []) {
        if (chat.moved_to != null && !live.has(chat.chat_id)) pointers.set(chat.chat_id, chat.moved_to);
      }
    }
    return pointers;
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [data, here.data, signature]);
  const answeredMachines = useMemo(
    () => [
      ...(here.data !== undefined && !here.isError ? (["here"] as MachineId[]) : []),
      ...others
        .filter((_, index) => remote[index].data !== undefined && !remote[index].isError)
        .map((machine) => machine.id),
    ],
    // `signature` represents every remote result; the query-result array itself is new on each render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [here.data, here.isError, signature],
  );
  return { ...here, data, moved, answeredMachines };
}

/**
 * The models a conversation may be moved to.
 *
 * Not polled: it changes when somebody edits `~/.nucleos/nucleos-models.yaml`, and a picker that
 * reshuffles under the cursor is worse than a stale one. `staleTime` of an hour rather than
 * `Infinity` so a daemon restart is eventually noticed.
 */
export function useAssistantModels(chatId?: string, scope?: "chat") {
  // `scope: "chat"` without a chat id is the front door: the menu of a chat that does not exist
  // yet, which carries the agy and Gemini API rows the daemon-wide menu leaves out.
  const newChat = chatId === undefined && scope === "chat";
  return useQuery({
    queryKey:
      chatId !== undefined
        ? chatKey(keys.chats.modelsFor(chatId), chatId)
        : newChat
          ? keys.chats.modelsNewChat
          : keys.chats.models,
    queryFn: () =>
      chatId !== undefined
        ? chatFetch<AssistantModels>(chatId, `/assistant/models?chat=${encodeURIComponent(chatId)}`)
        : apiFetch<AssistantModels>(newChat ? "/assistant/models?scope=chat" : "/assistant/models"),
    staleTime: 60 * 60 * 1000,
  });
}

/**
 * Models grouped by provider and family, newest first.
 *
 * An hour of `staleTime` and no retry: the daemon caches the vendor answer for a day and serves a
 * versioned fallback, so an error here means an older daemon, and the caller keeps its flat menu.
 */
export function useModelGroups(chatId?: string) {
  return useQuery({
    queryKey: chatId === undefined ? keys.chats.modelGroups : chatKey(keys.chats.modelGroupsFor(chatId), chatId),
    queryFn: () =>
      chatId === undefined
        ? apiFetch<ModelGroups>("/assistant/models/groups")
        : chatFetch<ModelGroups>(chatId, `/assistant/models/groups?chat=${encodeURIComponent(chatId)}`),
    staleTime: 60 * 60 * 1000,
    retry: false,
  });
}

/** Archived conversations across every paired machine, read only while the section is open. */
export function useArchivedChats(enabled: boolean) {
  const machines = useMachines();
  const archived = useQueries({
    queries: machines.map((machine) => ({
      queryKey: machineKey(keys.chats.archived, machine.id),
      queryFn: () =>
        machine.id === "here"
          ? apiFetch<ChatSummary[]>("/assistant/chats?archived=true")
          : apiFetch<ChatSummary[]>("/assistant/chats?archived=true", undefined, machine.id),
      enabled,
    })),
  });
  const signature = archived
    .map((result, index) => `${machines[index].id}:${result.dataUpdatedAt}:${result.isError}`)
    .join("|");
  const machineSignature = machines.map((machine) => `${machine.id}:${machine.name}`).join("|");
  const data = useMemo((): ChatRow[] | undefined => {
    const sources = machines.map((machine, index) => ({
      machine: machine.id,
      name: machines.length > 1 ? machine.name : undefined,
      chats: archived[index].data,
      failed: archived[index].isError,
    }));
    if (sources.every((source) => source.chats === undefined)) return undefined;
    return mergeChats(sources);
    // `signature` represents every query result; the query-result array itself is new on each render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [signature, machineSignature]);
  useEffect(() => {
    machines.forEach((machine, index) => {
      const chats = archived[index].data;
      if (machine.id !== "here" && chats !== undefined && !archived[index].isError) {
        rememberChatMachine(chats.map((chat) => chat.chat_id), machine.id);
      }
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [signature, machineSignature]);
  const failedMachines = machines.filter((_, index) => archived[index].isError);
  return {
    data,
    isError: failedMachines.length > 0,
    isPending: archived.some((result) => result.isPending),
    failedMachines,
  };
}

/** Return an archived conversation to the list. */
export function useRestoreChat() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (chatId: string) =>
      chatFetch<void>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}/restore`, { method: "POST" }),
    retry: false,
    onSuccess: () => void invalidateChatLists(queryClient),
  });
}

export function useChatGroups() {
  return useQuery({
    queryKey: keys.chats.groups,
    queryFn: () => apiFetch<ChatGroup[]>("/assistant/chat-groups"),
  });
}

/**
 * The groups of every machine this device can reach, merged by name (see `mergeGroups`). Each
 * machine's groups are cached on their own key; one that does not answer keeps its last groups and
 * is listed in `failedMachines`, and never hides the others.
 */
export function useAllChatGroups() {
  const machines = useMachines();
  const results = useQueries({
    queries: machines.map((machine) => ({
      queryKey: machineKey(keys.chats.groups, machine.id),
      queryFn: () =>
        machine.id === "here"
          ? apiFetch<ChatGroup[]>("/assistant/chat-groups")
          : apiFetch<ChatGroup[]>("/assistant/chat-groups", undefined, machine.id),
      placeholderData: keepPreviousData,
    })),
  });
  const signature = results
    .map((result, index) => `${machines[index].id}:${result.dataUpdatedAt}:${result.isError}`)
    .join("|");
  const data = useMemo(
    (): MergedGroup[] =>
      mergeGroups(
        machines.map((machine, index) => ({
          machine: machine.id,
          groups: Array.isArray(results[index].data) ? results[index].data : undefined,
        })),
      ),
    // `signature` represents every query result; the query-result array itself is new on each render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
    [signature],
  );
  const failedMachines = machines.filter((machine, index) => machine.id !== "here" && results[index].isError);
  // Machines whose group list was really read: a loading, errored or placeholder list says nothing
  // about whether a group of some name exists there.
  const loaded = machines
    .filter((_, index) => results[index].isSuccess && !results[index].isPlaceholderData)
    .map((machine) => machine.id);
  return { data, failedMachines, machines, loaded };
}

/** `apiFetch` to one machine; this machine's call is the unchanged two-argument one. */
function machineFetch<T>(machine: MachineId, path: string, init?: RequestInit): Promise<T> {
  if (machine !== "here") return apiFetch<T>(path, init, machine);
  return init === undefined ? apiFetch<T>(path) : apiFetch<T>(path, init);
}

/**
 * Refresh the group lists of every machine and the chat lists that carry `group_id`. A remote
 * machine's groups sit under `[machine, "chats", "groups"]`, outside `keys.chats.all`, so they are
 * named here: the prefix invalidation would not reach them.
 */
function invalidateGroups(queryClient: QueryClient): Promise<void> {
  return Promise.all([
    queryClient.invalidateQueries({ queryKey: keys.chats.groups }),
    queryClient.invalidateQueries({
      predicate: (query) =>
        query.queryKey.length === 3 && query.queryKey[1] === "chats" && query.queryKey[2] === "groups",
    }),
    invalidateChatLists(queryClient),
  ]).then(() => undefined);
}

/** The outcome of a change applied on several machines: those that refused it keep the old state. */
export interface GroupFanOut {
  failed: MachineId[];
  /** Machines that applied the change to some of their groups of that name but not all. */
  partial: MachineId[];
}

/**
 * Run one request per (machine, group id); a machine that fails is listed, the others still apply.
 * A machine where only some ids failed is `partial` as well as `failed`.
 */
async function fanOut(ids: GroupIds, run: (machine: MachineId, id: number) => Promise<unknown>): Promise<GroupFanOut> {
  const jobs = (Object.entries(ids) as [MachineId, number[]][]).map(async ([machine, list]) => {
    const settled = await Promise.allSettled(list.map((id) => run(machine, id)));
    const rejected = settled.filter((entry) => entry.status === "rejected").length;
    return { machine, rejected, all: settled.length };
  });
  const results = await Promise.all(jobs);
  return {
    failed: results.filter((r) => r.rejected > 0).map((r) => r.machine),
    partial: results.filter((r) => r.rejected > 0 && r.rejected < r.all).map((r) => r.machine),
  };
}

/** A new group is made on this machine only; another machine gets it when a chat there is moved in. */
export function useCreateChatGroup() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (name: string) =>
      apiFetch<ChatGroup>("/assistant/chat-groups", { method: "POST", body: JSON.stringify({ name }) }),
    retry: false,
    onSuccess: () => invalidateGroups(queryClient),
  });
}

/** Rename a merged group on every machine that holds it, each by its own id. */
export function useRenameChatGroup() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (v: { ids: GroupIds; name: string }) =>
      fanOut(v.ids, (machine, id) =>
        machineFetch<ChatGroup>(machine, `/assistant/chat-groups/${id}`, {
          method: "PATCH",
          body: JSON.stringify({ name: v.name }),
        }),
      ),
    retry: false,
    // Settled and not success: machines that applied the change must show it even if another did not.
    onSettled: () => invalidateGroups(queryClient),
  });
}

/** Deleting a group ungroups its conversations; it never archives them. Applies on every machine that holds it. */
export function useDeleteChatGroup() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (ids: GroupIds) =>
      fanOut(ids, (machine, id) => machineFetch<void>(machine, `/assistant/chat-groups/${id}`, { method: "DELETE" })),
    retry: false,
    onSettled: () => invalidateGroups(queryClient),
  });
}

/**
 * Put a conversation in a merged group, or `null` to ungroup it. The group id is the one the chat's
 * own machine gave it; when that machine has no group of that name yet, it is created there first.
 */
export function useMoveChatToGroup() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: async (v: { chatId: string; group: MergedGroup | null }) => {
      let groupId: number | null = null;
      if (v.group !== null) {
        const known = groupIdOn(v.group, chatMachineOf(v.chatId));
        groupId =
          known ??
          (
            await chatFetch<ChatGroup>(v.chatId, "/assistant/chat-groups", {
              method: "POST",
              body: JSON.stringify({ name: v.group.name }),
            })
          ).id;
      }
      await chatFetch<void>(v.chatId, `/assistant/chats/${encodeURIComponent(v.chatId)}/group`, {
        method: "PUT",
        body: JSON.stringify({ group_id: groupId }),
      });
    },
    retry: false,
    onSettled: () => invalidateGroups(queryClient),
  });
}

/** Put a conversation in a group, or `null` to ungroup it. */
export function useSetChatGroup() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (v: { chatId: string; groupId: number | null }) =>
      chatFetch<void>(v.chatId, `/assistant/chats/${encodeURIComponent(v.chatId)}/group`, {
        method: "PUT",
        body: JSON.stringify({ group_id: v.groupId }),
      }),
    retry: false,
    onSuccess: () => void invalidateChatLists(queryClient),
  });
}

/**
 * Turn automatic compaction on or off for one conversation.
 *
 * `onSuccess` returns the invalidation so the mutation stays pending until the list has landed: the
 * switch draws the row, and a click before then would send the old value again. `exact`, because
 * only the list carries this flag and the wait must not hang on anything else under the prefix.
 */
export function useSetChatAutoCompact() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (v: { chatId: string; enabled: boolean }) =>
      chatFetch<void>(v.chatId, `/assistant/chats/${encodeURIComponent(v.chatId)}/auto-compact`, {
        method: "PUT",
        body: JSON.stringify({ enabled: v.enabled }),
      }),
    retry: false,
    onSuccess: () => invalidateChatLists(queryClient),
  });
}

/** The transcript route's answer. */
interface TranscriptRead {
  untrusted_first_call?: { tool: string } | null;
  handed: Exchange[];
  turns: AssistantTurnRow[];
  queued: Waiting[];
  asks: Ask[];
  more?: boolean;
  notices: ChatNotice[];
}

/**
 * How long the transcript's poll goes on incremental reads before it reads in full again.
 *
 * The incremental read cannot see a settled turn change — a relay sent from it, a compaction
 * mark — and this bounds how long such a change can go unseen when nothing invalidated the query.
 */
export const TRANSCRIPT_FULL_READ_MS = 15_000;

/** When each conversation was last read in full, by chat id. */
const lastFullRead = new Map<string, number>();

/** Sent on the visible transcript poll so the daemon knows this conversation is open. */
export const CHAT_OPEN_HEADER = "X-Nucleos-Chat-Open";

/**
 * One conversation's transcript, oldest first.
 *
 * A history read can overtake the insert of a turn's row, so the message just sent would vanish
 * until a later poll. `merge` stops that: the fresh read is combined with the cache, where
 * `useSendMessage` puts a turn the instant the daemon answers with its id.
 *
 * Cadence is 1.5 s while any turn is live and 5 s once settled, never off, because a turn can land
 * from a channel while the window sits open.
 *
 * Most polls are incremental (`?after=` the settled watermark) and `merge` keeps the other turns as
 * the same objects. A full read happens on first load, after an invalidation, when the incremental
 * read says the page fell too far behind, and every {@link TRANSCRIPT_FULL_READ_MS}.
 *
 * Every read carries {@link CHAT_OPEN_HEADER}, which tells the daemon somebody is looking at this
 * conversation so it keeps the conversation's process warm.
 */
export function useChatTranscript(chatId: string | null) {
  // Re-render when the chat's machine becomes known (a chat opened by URL, before the list arrives).
  useChatLinks();
  const queryKey = keys.chats.detail(chatId ?? "");
  return useQuery({
    queryKey,
    queryFn: async ({ client }): Promise<Transcript> => {
      const path = `/assistant/chats/${encodeURIComponent(chatId ?? "")}`;
      const held = client.getQueryData<Transcript>(queryKey);
      const watermark = settledWatermark(held?.turns);
      const lastFull = lastFullRead.get(chatId ?? "") ?? 0;
      const invalidated = client.getQueryState(queryKey)?.isInvalidated ?? false;
      let incremental =
        watermark !== null && !invalidated && Date.now() - lastFull < TRANSCRIPT_FULL_READ_MS;
      const open = { headers: { [CHAT_OPEN_HEADER]: "1" } };
      const first = await chatFetch<TranscriptRead | undefined>(
        chatId ?? "",
        incremental ? `${path}?after=${watermark}` : path,
        open,
      );
      let read: TranscriptRead;
      if (incremental && (first === undefined || first.turns === undefined || first.more)) {
        // More turns past the watermark than one read returns: catching up piecewise would leave a
        // hole, so read in full. So is an incremental answer with no turns at all (an empty 204, or
        // a daemon that does not know `?after=`).
        incremental = false;
        read = await chatFetch<TranscriptRead>(chatId ?? "", path, open);
      } else {
        read = first as TranscriptRead;
      }
      if (!incremental) lastFullRead.set(chatId ?? "", Date.now());
      const fresh = read.turns.map(turnFromRow);
      // Re-read AFTER the awaits: a send writes its optimistic turn into the cache while this read
      // is on the wire, and merging with the pre-await snapshot would erase it. `held` keeps only
      // the watermark and the `more` answer, which belong to the moment the read was planned.
      const current = client.getQueryData<Transcript>(queryKey) ?? held;
      const local = current?.turns ?? [];
      const turns = merge(fresh, local);
      // `more` is about the oldest turn the PAGE holds, and this read only asks about the recent
      // hundred. Where the cache reaches further back than this read did, the last page load's
      // answer stands, or the "earlier turns" button would never go away.
      const reachesFurther =
        turns.length > 0 && fresh.length > 0 && turns[0].id < fresh[0].id;
      // Defaulted rather than trusted: an older daemon answers with no `handed`.
      return {
        untrusted_first_call: read.untrusted_first_call ?? null,
        handed: read.handed ?? [],
        queued: read.queued ?? [],
        asks: read.asks ?? [],
        // An incremental read says nothing about what lies above the page, so the held answer stands.
        more:
          incremental || reachesFurther ? (held?.more ?? false) : (read.more ?? false),
        notices: read.notices ?? [],
        turns,
      };
    },
    enabled: chatId !== null,
    refetchInterval: (query) =>
      conversationInterval(
        anyTurnLive(query.state.data?.turns) || (query.state.data?.asks?.length ?? 0) > 0,
      ),
    // A live turn or a held ask must not wait for the blurred cadence: the answer arriving and the
    // question waiting for a person are what a window behind another app most needs to show.
    meta: {
      urgentWhileBlurred: (query: { state: { data?: unknown } }) => {
        const data = query.state.data as Transcript | undefined;
        return anyTurnLive(data?.turns) || (data?.asks?.length ?? 0) > 0;
      },
    },
  });
}

/**
 * The open conversation's poll cadence: `POLL.turn` while a turn is live, `POLL.queue` once settled.
 * Never off, because nothing else tells an open conversation about a turn arriving from outside the
 * shell (IDE, a channel, the autopilot); the list poll does not invalidate this query.
 */
export function conversationInterval(turnLive: boolean): number {
  return turnLive ? POLL.turn : POLL.queue;
}

/**
 * The page of turns above the one the transcript is holding.
 *
 * A mutation, not a query: it is a gesture ("earlier turns") with no stable cache key.
 *
 * It writes into the transcript's own cache, which works because `merge` keeps anything the cache
 * has that the daemon's read did not return, so the opened history survives every poll.
 */
export function useOlderTurns(chatId: string) {
  const queryClient = useQueryClient();
  const queryKey = keys.chats.detail(chatId);
  return useMutation({
    mutationFn: async () => {
      const held = queryClient.getQueryData<Transcript>(queryKey);
      const oldest = held?.turns[0]?.id;
      // Nothing held means nothing to be above. The button is not drawn in that state either;
      // this is the guard that makes that a fact rather than a convention.
      if (oldest === undefined) return { turns: [] as Turn[], more: false };
      const read = await chatFetch<{ turns: AssistantTurnRow[]; more?: boolean }>(
        chatId,
        `/assistant/chats/${encodeURIComponent(chatId)}?before=${oldest}`,
      );
      return { turns: read.turns.map(turnFromRow), more: read.more ?? false };
    },
    retry: false,
    onSuccess: (page) => {
      queryClient.setQueryData<Transcript>(queryKey, (held) =>
        held === undefined
          ? held
          : { ...held, more: page.more, turns: merge(page.turns, held.turns) },
      );
    },
  });
}

/**
 * What one turn's tools answered.
 *
 * `enabled`, not eager: the transcript deliberately arrives without these (see the daemon's
 * `ToolCall::result`). Never polled, never stale: a settled turn's tool answers do not change.
 */
export function useTurnTools(turnId: number, enabled: boolean, chatId?: string) {
  useChatLinks();
  return useQuery({
    // Turn ids are small integers per machine, so a remote chat's turn is keyed and fetched on its own machine.
    queryKey: chatId === undefined ? keys.chats.turnTools(turnId) : chatKey(keys.chats.turnTools(turnId), chatId),
    queryFn: () =>
      chatId === undefined
        ? apiFetch<{ did: ToolCall[] }>(`/assistant/turns/${turnId}/tools`)
        : chatFetch<{ did: ToolCall[] }>(chatId, `/assistant/turns/${turnId}/tools`),
    enabled,
    staleTime: Infinity,
  });
}

/** One thing that was said, and the conversation it was said in. */
export interface SaidHit {
  chat_id: string;
  title: string | null;
  turn_id: number;
  /** `asked` or `answered` — which half of the exchange matched. */
  side: string;
  /** The words around the hit, with an ellipsis on whichever side was cut. */
  excerpt: string;
  created_at: string;
}

/**
 * Something that was SAID, across every conversation.
 *
 * The palette's own matching is over titles; this finds a sentence. Two characters minimum before
 * it asks: one would match every conversation, and the list throws all but forty away.
 */
export function useSaid(query: string) {
  const trimmed = query.trim();
  return useQuery({
    queryKey: keys.chats.said(trimmed),
    queryFn: () => apiFetch<SaidHit[]>(`/assistant/search?q=${encodeURIComponent(trimmed)}`),
    enabled: trimmed.length >= 2,
    // Long enough that walking back through a word does not re-ask for every prefix, short enough
    // that a search run after a conversation has moved on says something current.
    staleTime: 30_000,
  });
}

/** How long a paired machine gets to answer a search before the others are shown without it. */
export const REMOTE_SEARCH_TIMEOUT_MS = 4_000;
/** Typing pauses this long before a paired machine is asked; this machine answers at once. */
export const REMOTE_SEARCH_DEBOUNCE_MS = 250;
/** The most hits one search lists, the same ceiling the daemon applies to its own answer. */
export const SAID_LIMIT = 40;

/** A search hit and the machine it was found on. */
export type SaidHitFrom = SaidHit & { machine: MachineId; machineName: string };

/** Run `call` with an abort signal that fires, and a rejection that follows, after `ms`. */
function withDeadline<T>(call: (signal: AbortSignal) => Promise<T>, ms: number): Promise<T> {
  const controller = new AbortController();
  return new Promise<T>((resolve, reject) => {
    const timer = setTimeout(() => {
      controller.abort();
      reject(new Error("the machine did not answer in time"));
    }, ms);
    call(controller.signal).then(
      (value) => {
        clearTimeout(timer);
        resolve(value);
      },
      (error) => {
        clearTimeout(timer);
        reject(error);
      },
    );
  });
}

/** Link a hit's chat to the machine it was found on; call before navigating to it. */
export function linkSaidHit(hit: Pick<SaidHitFrom, "chat_id" | "machine">): void {
  if (hit.machine !== "here") rememberChatMachine([hit.chat_id], hit.machine);
}

/**
 * {@link useSaid} across every paired machine. This machine is asked at once, the others after a
 * short pause in typing and with a deadline; whichever answers is listed, newest first, and a
 * machine that errors or times out is reported in `failedMachines` instead of being cached as
 * "no hits". Every hit remembers the machine it came from.
 */
export function useSaidAll(query: string) {
  const machines = useMachines();
  const trimmed = query.trim();
  const [settled, setSettled] = useState(trimmed);
  useEffect(() => {
    const timer = setTimeout(() => setSettled(trimmed), REMOTE_SEARCH_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  }, [trimmed]);
  const results = useQueries({
    queries: machines.map((machine) => {
      const local = machine.id === "here";
      const asked = local ? trimmed : settled;
      const path = `/assistant/search?q=${encodeURIComponent(asked)}`;
      return {
        queryKey: machineKey(keys.chats.said(asked), machine.id),
        queryFn: () =>
          local
            ? apiFetch<SaidHit[]>(path)
            : withDeadline((signal) => apiFetch<SaidHit[]>(path, { signal }, machine.id), REMOTE_SEARCH_TIMEOUT_MS),
        enabled: asked.length >= 2,
        staleTime: 30_000,
        retry: false,
      };
    }),
  });
  // While the debounce has not caught up, a remote result belongs to the text before this one:
  // it is not shown beside this machine's hits for the new text.
  const caughtUp = settled === trimmed;
  const usable = (machine: { id: string }, index: number) =>
    machine.id === "here" || caughtUp ? results[index] : undefined;
  const signature = `${caughtUp}|${results.map((result, index) => `${machines[index].id}:${result.dataUpdatedAt}:${result.isError}`).join("|")}`;
  const data = useMemo((): SaidHitFrom[] | undefined => {
    const shown = machines.map((machine, index) => usable(machine, index));
    if (trimmed.length < 2 || shown.every((result) => result?.data === undefined)) return undefined;
    const hits = machines.flatMap((machine, index) =>
      (shown[index]?.data ?? []).map((hit) => ({ ...hit, machine: machine.id, machineName: machine.name })),
    );
    return hits.sort((a, b) => b.created_at.localeCompare(a.created_at)).slice(0, SAID_LIMIT);
    // `signature` stands for the results: the array itself is new on every render.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [signature, trimmed, machines]);
  const failedMachines =
    trimmed.length < 2 ? [] : machines.filter((machine, index) => usable(machine, index)?.isError === true);
  return { data, failedMachines, isError: failedMachines.length > 0 };
}

/**
 * Whether this machine has a model that can answer a conversation.
 *
 * Reports what startup resolved, which cannot change without a daemon restart: read once, never
 * polled.
 */
export function useLocalModel() {
  return useQuery({
    queryKey: keys.chats.localModel,
    queryFn: () => apiFetch<{ available: boolean }>("/assistant/local-model"),
  });
}

/** `GET /assistant/local-model/pull` — one download of a local model, as it goes. */
export interface LocalPull {
  model: string;
  /**
   * `done` and `failed` are both "not running" but stay apart: collapsing them would swallow a
   * failure reason or leave a spinner after success.
   */
  state: "running" | "done" | "failed";
  /** Ollama's own word for what it is doing — `pulling manifest`, `success`. */
  status: string;
  /**
   * `null` until something has said how big the download is. Not `0`: a bar at zero reads as stuck.
   */
  percent: number | null;
  /** What Ollama said, on `failed`, and `null` otherwise. */
  error: string | null;
}

/**
 * How a download of a local model is going, or `null` if this daemon has not been
 * asked to fetch anything since it started.
 *
 * `null` and not `undefined`: the daemon answers `204`, which {@link apiFetch} turns into
 * `undefined`, and react-query treats that as a failed query. Mapped here, not at every reader.
 *
 * Polled only while something is running; {@link usePullLocalModel} invalidates this on a start.
 */
export function useLocalPull() {
  return useQuery({
    queryKey: keys.chats.localPull,
    queryFn: async ({ client }) => {
      const before = client.getQueryData<LocalPull | null>(keys.chats.localPull);
      const pull = (await apiFetch<LocalPull | undefined>("/assistant/local-model/pull")) ?? null;
      // A model the menu listed as missing is now on disk. Fired on the TRANSITION, not on every
      // read of a finished download.
      if (pull?.state === "done" && before?.state === "running") {
        void client.invalidateQueries({ queryKey: keys.chats.models });
      }
      return pull;
    },
    refetchInterval: (query) => (query.state.data?.state === "running" ? POLL.fast : false),
  });
}

/**
 * What a model weighs, and whether this machine can carry it.
 *
 * `fit` is four-valued and `unknown` (the registry could not be asked) is permission, not a
 * verdict: treating it as "will not run" would refuse a working model whenever the network hiccups.
 *
 * `enabled` keeps this from being asked for every menu row: only a model this machine does NOT
 * have has an open question. No `refetchInterval`: sizes and memory do not move.
 */
export interface LocalSize {
  model: string;
  /** `null` when the registry could not be read. Never `0`, which would grade as "fits". */
  bytes: number | null;
  /** This machine's physical RAM. `null` when it could not be measured. */
  memory: number | null;
  fit: "comfortable" | "tight" | "too_big" | "unknown";
  /** Why the size is unknown, when it is. Never shown as an error banner. */
  error: string | null;
}

export function useLocalSize(model: string | null) {
  return useQuery({
    queryKey: keys.chats.localSize(model ?? ""),
    queryFn: () =>
      apiFetch<LocalSize>(`/assistant/local-model/size?model=${encodeURIComponent(model!)}`),
    enabled: model !== null,
    staleTime: Infinity,
  });
}

/**
 * Fetch a local model this machine does not have.
 *
 * The daemon answers when the download STARTS, so the answer is the first frame of progress, never
 * a completion; {@link useLocalPull} reports done.
 *
 * `retry: false`, like every mutation here: a refusal is semantic (unknown model, download already
 * running). This hook cannot know when the download completes; the polling reader refreshes the
 * menu.
 */
export function usePullLocalModel() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (model: string) =>
      apiFetch<LocalPull>("/assistant/local-model/pull", {
        method: "POST",
        body: JSON.stringify({ model }),
      }),
    retry: false,
    onSuccess: (pull) => {
      queryClient.setQueryData(keys.chats.localPull, pull);
    },
  });
}

/**
 * The conversations already had in the IDE that this daemon could continue.
 *
 * `enabled`, not always-on: it is offered only from the "new conversation" picker, and a scan on
 * every visit would be wasted.
 */
export function useIdeSessions(enabled: boolean, watch = false) {
  return useQuery({
    queryKey: keys.chats.ideSessions,
    queryFn: () => apiFetch<IdeSession[]>("/assistant/ide-sessions"),
    enabled,
    // The daemon re-reads the CLI's own store on every request (uncached; it changes whenever a
    // session is typed into), so the window polls to match.
    //
    // Opt-in: the editor door watches conversations that may be happening, while the project form
    // only wants the directories as suggestions and does not need re-reading every few seconds.
    refetchInterval: watch ? POLL.fast : false,
  });
}

/**
 * Where this conversation runs, and whether that gives it tools.
 *
 * Not polled: it changes only through mutations in this window (pointing at a project, wiring its
 * hook), which invalidate it.
 */
/** One conversation on a relayed turn's path. */
export interface ChainStep {
  chat_id: string;
  /** Null on a conversation nobody has named yet. */
  title: string | null;
}

/**
 * The whole path a relayed turn travelled, root first — including the
 * conversation reading it.
 *
 * `enabled` because this is asked on hover, never on load (the transcript polls every 1.5 s while
 * live). `staleTime: Infinity` because a turn's chain is history and cannot change.
 */
export function useRelayChain(chatId: string, turnId: number, enabled: boolean) {
  return useQuery({
    queryKey: keys.chats.relayChain(chatId, turnId),
    queryFn: () =>
      chatFetch<{ chain: ChainStep[] }>(
        chatId,
        `/assistant/chats/${encodeURIComponent(chatId)}/turns/${turnId}/chain`,
      ),
    enabled,
    staleTime: Infinity,
  });
}

/**
 * Hands a turn to another conversation, as the person rather than as the model.
 *
 * `chatId` is the DESTINATION, matching the daemon's route; the source is derived from the turn
 * (a turn belongs to exactly one conversation).
 *
 * Both sides are invalidated on success and neither is optimistic: the daemon may refuse the hop
 * (a cycle, a chain too deep), so drawing either early could show a message that never left.
 */
export function useForwardTurn() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({
      toChatId,
      fromTurnId,
      text,
    }: {
      toChatId: string;
      fromTurnId: number;
      text: string;
    }) =>
      chatFetch<{ turn_id?: number; queued?: boolean }>(
        toChatId,
        `/assistant/chats/${encodeURIComponent(toChatId)}/forward`,
        { method: "POST", body: JSON.stringify({ from_turn_id: fromTurnId, text }) },
      ),
    retry: false,
    onSuccess: (_result, { toChatId }) => {
      void queryClient.invalidateQueries({ queryKey: keys.chats.detail(toChatId) });
      void invalidateChatLists(queryClient);
    },
  });
}

/**
 * Hands words to a conversation on ANOTHER machine, as a plain message from the person.
 *
 * A relay needs the source turn in the destination's own database, and daemons do not talk to each
 * other. So the shell sends the text as an ordinary message under a header saying where it came
 * from: no agent hop, no relay chain, nothing recorded on the source. Not optimistic: the
 * destination may be busy or gone.
 */
export function useForwardAsMessage() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ toChatId, text }: { toChatId: string; text: string }) =>
      chatFetch<{ turn_id?: number; queued?: boolean }>(toChatId, "/assistant/message", {
        method: "POST",
        body: JSON.stringify({ chat_id: toChatId, text, images: [], wait_if_busy: true }),
      }),
    retry: false,
    onSuccess: (_result, { toChatId }) => {
      void queryClient.invalidateQueries({ queryKey: chatKey(keys.chats.detail(toChatId), toChatId) });
      void invalidateChatLists(queryClient);
    },
  });
}

export function useChatProject(chatId: string) {
  return useQuery({
    queryKey: keys.chats.project(chatId),
    queryFn: () =>
      chatFetch<ChatProject>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}/project`),
  });
}

/** One row of `GET /assistant/chats/{id}/tasks`: work a turn launched, which may outlive it. */
export interface ChatTask {
  id: number;
  chat_id: string;
  launched_by_run_id: number;
  tool_use_id: string;
  task_id: string | null;
  kind: "subagent" | "background_bash" | "background_agent";
  subagent_type: string | null;
  model: string | null;
  status: "running" | "completed" | "failed" | "stopped" | "orphaned";
  started_at: string;
  finished_at: string | null;
  total_tokens: number | null;
  cost_usd: number | null;
  summary: string | null;
}

/** A conversation's tasks; polled while one runs or a turn is live (rows land at turn end). */
export function useChatTasks(chatId: string, enabled: boolean, live: boolean) {
  return useQuery({
    queryKey: keys.chats.tasks(chatId),
    queryFn: async () =>
      (await chatFetch<ChatTask[] | undefined>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}/tasks`)) ??
      [],
    enabled,
    refetchInterval: (query) =>
      live || (query.state.data ?? []).some((t) => t.status === "running") ? POLL.fast : false,
  });
}

/**
 * What was said in the conversation this one was picked up from, oldest first.
 *
 * Read on the request, not held: the store is the CLI's and changes whenever a session is typed
 * into. Not polled, but the key sits under `keys.chats.all`, so a mutation here refetches it.
 */
export function useIdeConversation(sessionId: string | null, watch = false) {
  return useQuery({
    queryKey: keys.chats.ideSession(sessionId ?? ""),
    queryFn: () =>
      apiFetch<Conversation>(`/assistant/ide-sessions/${encodeURIComponent(sessionId ?? "")}`),
    enabled: sessionId !== null,
    // Opt-in: the editor door watches a conversation that may be live, while a picked-up one shows
    // where it CAME from, which is settled and not worth polling.
    refetchInterval: watch ? POLL.fast : false,
  });
}

/**
 * What is different in this conversation's project, as `git diff` writes it.
 *
 * **`apiText`, never `apiFetch`**: the route answers with a bare string, and a
 * clean tree answers with an empty one — which `apiFetch` would try to parse as
 * JSON and refuse.
 *
 * On demand, never polled (`enabled`): it walks a working tree. `staleTime: 0` because the answer
 * changes whenever the conversation does anything.
 */
export function useChatDiff(chatId: string, enabled: boolean) {
  return useQuery({
    queryKey: keys.chats.diff(chatId),
    queryFn: () => {
      const path = `/assistant/chats/${encodeURIComponent(chatId)}/diff`;
      const machine = chatMachineOf(chatId);
      return machine === "here" ? apiText(path) : apiText(path, undefined, machine);
    },
    enabled,
    staleTime: 0,
  });
}

/* --------------------------------------------------------------- writes -- */

/**
 * Say something in a conversation.
 *
 * `turn_id` comes back before the turn has answered and is written straight into the transcript's
 * cache as a live turn; `useChatTranscript`'s `merge` protects it from a lagging history read.
 */
export function useSendMessage(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ text, images, idempotencyKey }: { text: string; images: Attachment[] } & IdempotentCall) =>
      // `wait_if_busy` turns a 409 into a place in the queue. A person wants their words kept; a
      // channel sidecar, which gives up on a turn after a timeout, would rather be refused.
      chatFetch<{ turn_id?: number; queued?: boolean }>(
        chatId,
        "/assistant/message",
        withIdempotencyKey(
          {
            method: "POST",
            body: JSON.stringify({ chat_id: chatId, text, images, wait_if_busy: true }),
          },
          idempotencyKey,
        ),
      ),
    retry: false,
    // Drawn before the daemon answers, so Send does not look unheard. The id is far above any real
    // one so `merge` sorts it last; `onSuccess` swaps in the real id and `onError` removes it.
    onMutate: ({ text }): { optimistic: Turn } => {
      const optimistic = optimisticTurn(Number.MAX_SAFE_INTEGER - ++optimisticSeq, text);
      writeTurns(queryClient, chatId, (turns) => merge(turns, [optimistic]));
      return { optimistic };
    },
    onError: (_error, _vars, context) => {
      if (context === undefined) return;
      writeTurns(queryClient, chatId, (turns) =>
        turns.filter((turn) => turn.id !== context.optimistic.id),
      );
    },
    onSuccess: (result, _vars, context) => {
      const placeholder = context?.optimistic;
      // Queued, not run: there is no turn to draw. The placeholder goes, and the transcript's own
      // read carries what is waiting.
      if (result.turn_id === undefined || placeholder === undefined) {
        if (placeholder !== undefined) {
          writeTurns(queryClient, chatId, (turns) =>
            turns.filter((turn) => turn.id !== placeholder.id),
          );
        }
        refreshTail(queryClient, chatId);
        return;
      }
      const real: Turn = { ...placeholder, id: result.turn_id };
      // The daemon's own row, if a read already brought it, wins over this guess (`merge` keeps the
      // first argument's turn on a shared id).
      writeTurns(queryClient, chatId, (turns) =>
        merge(
          turns.filter((turn) => turn.id !== placeholder.id),
          [real],
        ),
      );
      refreshTail(queryClient, chatId);
    },
  });
}

/** Run a slash command in a conversation: the daemon parses `text` and answers with a card, a prompt or a control. */
export function postChatCommand(chatId: string, text: string): Promise<CommandResult> {
  return chatFetch<CommandResult>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}/command`, {
    method: "POST",
    body: JSON.stringify({ text }),
  });
}

/**
 * `postChatCommand` as a mutation. A prompt result is a turn started (or queued), so it refreshes
 * the transcript the way a sent message does; a card or a control touches nothing cached.
 */
export function useChatCommand(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (text: string) => postChatCommand(chatId, text),
    retry: false,
    onSuccess: (result, text) => {
      if (result.kind !== "prompt") return;
      // A turn started: drawn at once under its real id, with the line as typed for `asked`. Not
      // before the answer, because only the daemon knows whether a line is a turn at all. The
      // daemon's own row, once read, wins on the shared id. Queued (no id): the read carries it.
      if (result.turn_id !== undefined) {
        const turn = optimisticTurn(result.turn_id, text);
        writeTurns(queryClient, chatId, (turns) => merge(turns, [turn]));
      }
      refreshTail(queryClient, chatId);
    },
  });
}

/** Counts the optimistic turns this window has drawn, so two sends in a row get distinct ids. */
let optimisticSeq = 0;

/**
 * The turn a send draws before the daemon has answered: `asked` is what was just typed, everything
 * else is unknown until the next read.
 */
function optimisticTurn(id: number, text: string): Turn {
  return {
        id,
        asked: text,
        answer: null,
        status: "pending",
        cost_usd: null,
        answeredBy: null,
        sessionId: null,
        // This window's clock, not the daemon's: the daemon has not answered yet and this row is
        // gone once it does. It only has to be right about "just now".
        createdAt: new Date().toISOString(),
        // No pictures: they sit on disk under names only the daemon knows (it names them after the
        // turn id), and a guessed path would draw a broken image.
        images: [],
        // Nothing has run and nothing has been thought: this turn has not started.
        thought: [],
        thoughtTokens: null,
        // Nothing has been sent, so nothing has been measured. The daemon's reading arrives with
        // the turn it belongs to; inventing one here would draw a number this side made up.
        contextFill: null,
        window: null,
        // Nothing has run, so nothing has been summarised: that is a fact about a turn that ended,
        // and this one has not started.
        compacted: false,
        // A `/compact` goes through the command route, never this optimistic row.
        compaction: false,
        // Nothing has been run yet, and this turn has not even reached the CLI. The empty list is
        // the truth about it, not a placeholder — the live view replaces it as calls happen.
        did: [],
        // Nothing has been relayed by a turn that has not started. The daemon's own read replaces
        // this the moment one is.
        relayedTo: [],
        // Null, and it can be nothing else here: this optimistic row exists because the PERSON at
        // this window just sent the message. A relayed turn is never drawn this way — it is born in
        // another conversation and reaches this one through the daemon's own read.
        relayedFrom: null,
        unprompted: false,
  };
}

/**
 * Rewrite the turns of one conversation's cached transcript.
 *
 * Writes a `Transcript`, the shape this key holds: `setQueryData` is TOLD the type, so a wrong
 * shape fails at runtime inside `merge`, not at type check. What is handed, queued, asked and
 * noticed is carried through untouched (dropping any would blank part of the page on every send,
 * e.g. the answer buttons of an ask), and so is `more`. With no cached transcript a removal writes
 * nothing.
 */
function writeTurns(
  queryClient: QueryClient,
  chatId: string,
  change: (turns: Turn[]) => Turn[],
): void {
  queryClient.setQueryData<Transcript>(keys.chats.detail(chatId), (current) => {
    const turns = change(current?.turns ?? []);
    if (current === undefined && turns.length === 0) return undefined;
    return {
      untrusted_first_call: current?.untrusted_first_call ?? null,
      handed: current?.handed ?? [],
      queued: current?.queued ?? [],
      asks: current?.asks ?? [],
      more: current?.more ?? false,
      notices: current?.notices ?? [],
      turns,
    };
  });
}

/**
 * Ask again for what a mutation changed at the TAIL of the open conversation, and for the list.
 *
 * The transcript is REFETCHED, not invalidated: an invalidation makes the next read a full one (see
 * `useChatTranscript`), a refetch keeps it incremental. So the list is invalidated with the open
 * conversation's own detail left out, since `keys.chats.all` is a prefix of it. The list's
 * "thinking…" reading and `waiting` count depend on this conversation's state.
 */
function refreshTail(queryClient: QueryClient, chatId: string): void {
  void queryClient.refetchQueries({
    queryKey: keys.chats.detail(chatId),
    exact: true,
    type: "active",
  });
  const detail = keys.chats.detail(chatId);
  void queryClient.invalidateQueries({
    queryKey: keys.chats.all,
    predicate: (query) =>
      !(query.queryKey[1] === detail[1] && query.queryKey[2] === detail[2]),
  });
  // The other machines' lists sit under a machine-scoped key outside that prefix.
  void invalidateChatLists(queryClient);
}

/**
 * Open a conversation and say the first thing in it, as one gesture.
 *
 * The front door is a box you type into, so opening collapses into typing. Two requests, because
 * the daemon has two routes and the id must exist before anything can be said into it.
 *
 * Not a wrapper over the two hooks below: `useSendMessage` closes over a chat id at render time,
 * and this id does not exist until halfway through the call.
 *
 * A failure between the two leaves an empty conversation open and the words unsent, visibly (the
 * list gains a row, the box keeps the text); deleting it silently would destroy a billed object.
 */
export function useStartConversation() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: async ({
      model,
      effort,
      permissionMode,
      text,
      images,
      continueSession,
      holdFirstMessage,
      machine = "here",
    }: {
      /** Where the conversation runs. It is linked to that machine before anything else is sent. */
      machine?: MachineId;
      model?: string;
      effort?: string;
      text: string;
      images: Attachment[];
      /**
       * An editor session this conversation carries on from, or nothing.
       *
       * Here rather than in a hook of its own: continuing one is the same gesture as opening, and
       * the first message is what brings it here.
       */
      continueSession?: string;
      /**
       * What the conversation may do without asking, from its first message.
       *
       * On the opening call for the model's reason (nothing to PATCH until it returns), and it
       * matters more here: sending one message on `auto` first would be one message too late for
       * `plan`, the rung people reach for BEFORE letting an agent near a codebase.
       */
      permissionMode?: PermissionMode;
      /**
       * Open the conversation and do NOT send the words yet.
       *
       * The front door's case: a conversation opened there has no project, and it must not start
       * before it has one. The caller holds the words (see `chats/held.ts`) and the conversation's
       * own composer sends them once a project is chosen.
       */
      holdFirstMessage?: boolean;
    }) => {
      // The model travels on the opening call, not a later PATCH: there is nothing to PATCH until
      // this returns, and a late correction is visible and wrong if it fails. It also carries the
      // brain, which the daemon derives from the choice.
      const opening = {
        method: "POST",
        body: JSON.stringify({
          model,
          effort,
          permission_mode: permissionMode,
          continue_session: continueSession,
        }),
      };
      const opened =
        machine === "here"
          ? await apiFetch<{ chat_id: string }>("/assistant/chats", opening)
          : await apiFetch<{ chat_id: string }>("/assistant/chats", opening, machine);
      // Linked before the first message and before the caller navigates: everything after this
      // reads the link, so the words cannot be sent to a different machine than the chat is on.
      rememberChatMachine([opened.chat_id], machine);
      if (holdFirstMessage === true) return opened;
      await chatFetch<{ turn_id?: number; queued?: boolean }>(opened.chat_id, "/assistant/message", {
        method: "POST",
        body: JSON.stringify({
          chat_id: opened.chat_id,
          text,
          images,
          wait_if_busy: true,
        }),
      });
      return opened;
    },
    retry: false,
    onSuccess: (_opened, variables) => {
      void queryClient.invalidateQueries({ queryKey: keys.chats.all });
      if (variables.machine !== undefined && variables.machine !== "here") {
        void queryClient.invalidateQueries({ queryKey: machineKey(keys.chats.all, variables.machine) });
      }
    },
  });
}

/* `useCreateChat` and its `NewChat` stood here: a conversation opened with no first message,
   which was how an editor session used to be picked up — a button, and then an empty chat. Nothing
   opens a conversation that way any more. Both doors work the same: you say something, and saying
   it is what opens one. `useStartConversation` is that, and its `continueSession` is the only part
   of this that survived. */

/** A turn's live record, scoped to its chat's machine: turn ids repeat across machines. */
export function liveTurnKey(turnId: number, chatId?: string) {
  return chatId === undefined ? keys.chats.live(turnId) : chatKey(keys.chats.live(turnId), chatId);
}

/**
 * A turn while it is still being written.
 *
 * `undefined` is the daemon's `204`: nothing is writing (a turn that ended, or one this daemon
 * never started), never "the turn said nothing" — so the caller falls back to "thinking".
 *
 * Enabled only while the turn is live, which also stops the poll: a landed turn has its answer in
 * the transcript.
 *
 * With `stream`, the words arrive over the daemon's event stream and are written straight into the
 * query cache; the poll stays off. If the stream cannot open or drops, the hook falls back to the
 * poll silently. On `end` the last state stays until the transcript settles the turn.
 */
export function useLiveTurn(
  turnId: number,
  alive: boolean,
  options: { stream?: boolean; chatId?: string } = {},
) {
  const queryClient = useQueryClient();
  const wantStream = options.stream === true && alive;
  const chatId = options.chatId;
  useChatLinks();
  const liveKey = liveTurnKey(turnId, chatId);
  const [mode, setMode] = useState<"stream" | "poll">("stream");

  useEffect(() => {
    if (!wantStream) return;
    const controller = new AbortController();
    const { signal } = controller;
    setMode("stream");
    void (async () => {
      // A dropped stream degrades to the poll only while it is being retried: a
      // restart of the daemon must not leave the turn polling for good.
      for (let attempt = 0; !signal.aborted; attempt += 1) {
        const outcome = await streamLiveTurn(turnId, {
          signal,
          onLive: (live) => queryClient.setQueryData(liveTurnKey(turnId, chatId), live),
          // Read at each attempt: the stream must follow the chat's machine, never this one's.
          ...(chatId === undefined ? {} : { machine: chatMachineOf(chatId) }),
        });
        if (signal.aborted) return;
        if (outcome === "ended") {
          // The stream ending IS the turn settling: ask for the transcript at once instead of
          // waiting up to a poll interval for the row to say so. An aborted stream is the page
          // leaving, not the turn ending, so it asks for nothing.
          if (chatId !== undefined) {
            refreshTail(queryClient, chatId);
            void queryClient.invalidateQueries({ queryKey: keys.chats.all });
          }
          return;
        }
        setMode("poll");
        await new Promise<void>((resolve) => {
          const timer = setTimeout(resolve, backoffDelay(attempt));
          signal.addEventListener("abort", () => (clearTimeout(timer), resolve()), { once: true });
        });
        if (signal.aborted) return;
        setMode("stream");
      }
    })();
    return () => controller.abort();
  }, [turnId, wantStream, queryClient, chatId]);

  return useQuery({
    queryKey: liveKey,
    queryFn: () =>
      chatId === undefined
        ? apiFetch<LiveTurn | undefined>(`/assistant/${turnId}/live`)
        : chatFetch<LiveTurn | undefined>(chatId, `/assistant/${turnId}/live`),
    enabled: alive && (!wantStream || mode === "poll"),
    refetchInterval: POLL.turn,
  });
}

/**
 * A turn's live state as the cache holds it, without ever asking the daemon.
 *
 * For a reader that only wants to show what `useLiveTurn` (mounted elsewhere) has already written —
 * `enabled: false` means no fetch and no poll, so a second observer costs nothing.
 */
export function useLiveTurnSnapshot(turnId: number, chatId?: string): LiveTurn | undefined {
  useChatLinks();
  return useQuery({
    queryKey: liveTurnKey(turnId, chatId),
    queryFn: () => apiFetch<LiveTurn | undefined>(`/assistant/${turnId}/live`),
    enabled: false,
  }).data;
}

/**
 * The names this conversation offers for an `@`, for what has been typed so far.
 *
 * `null` means no mention is being typed: the query is disabled rather than fired with an empty
 * string, which is a different question. Previous data is kept while the next keystroke resolves,
 * so the list narrows instead of flickering.
 */
export function useChatFiles(chatId: string, query: string | null) {
  return useQuery({
    queryKey: keys.chats.files(chatId, query ?? ""),
    queryFn: () =>
      chatFetch<Mentions>(
        chatId,
        `/assistant/chats/${encodeURIComponent(chatId)}/files?q=${encodeURIComponent(query ?? "")}`,
      ),
    enabled: query !== null,
    placeholderData: keepPreviousData,
    // A checkout does not change between keystrokes; do not re-walk it.
    staleTime: 10_000,
    retry: false,
  });
}

/**
 * The slash commands available before there is a conversation, narrowed by what has been typed.
 *
 * The front door's own, since there is no chat id yet: the personal commands and the installed
 * plugins', never a project's (there is no directory).
 */
export function useCommands(query: string | null) {
  return useQuery({
    queryKey: keys.chats.frontCommands(query ?? ""),
    queryFn: () =>
      apiFetch<{ commands: Command[] }>(
        `/assistant/commands?q=${encodeURIComponent(query ?? "")}`,
      ),
    enabled: query !== null,
    placeholderData: keepPreviousData,
    staleTime: 10_000,
    retry: false,
  });
}

/**
 * The slash commands this conversation can run, narrowed by what has been typed.
 *
 * `null` disables it, as the file completion does. No `rooted` in the answer: a conversation with no
 * directory still has the person's own commands and every plugin's.
 */
export function useChatCommands(chatId: string, query: string | null) {
  return useQuery({
    queryKey: keys.chats.commands(chatId, query ?? ""),
    queryFn: () =>
      chatFetch<{ commands: Command[] }>(
        chatId,
        `/assistant/chats/${encodeURIComponent(chatId)}/commands?q=${encodeURIComponent(query ?? "")}`,
      ),
    enabled: query !== null,
    placeholderData: keepPreviousData,
    // Short, not zero: a command is a file somebody may have just written. Ten seconds spares the
    // disk between keystrokes yet shows a new command while you look.
    staleTime: 10_000,
    retry: false,
  });
}

/**
 * Takes a message back off the queue before it is sent.
 *
 * A 404 is not worth showing: the daemon sent that message just before the click landed. Either
 * way the transcript is asked again.
 */
export function useDropQueued(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (queuedId: number) =>
      chatFetch<void>(
        chatId,
        `/assistant/chats/${encodeURIComponent(chatId)}/queue/${queuedId}`,
        { method: "DELETE" },
      ),
    retry: false,
    onSettled: () => refreshTail(queryClient, chatId),
  });
}

/**
 * Point a conversation at the project it is about.
 *
 * The only way a conversation opened here gets tools. The daemon refuses a path that is not an
 * absolute directory, so a typo comes back as a refusal.
 *
 * It also drops the session the conversation was on, which is why the transcript is invalidated
 * too: the next turn starts a fresh one, in the new tree.
 */
export function useSetChatProject(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (cwd: string) =>
      chatFetch<void>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}`, {
        method: "PATCH",
        body: JSON.stringify({ cwd }),
      }),
    retry: false,
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: keys.chats.project(chatId) });
      void queryClient.invalidateQueries({ queryKey: keys.chats.all });
    },
  });
}

/**
 * Move this conversation to another rung.
 *
 * A state, not a per-turn choice ("plan this", read it, then "go"). The running turn keeps the
 * rung it started on (the daemon snapshots it), so this always means the NEXT message.
 *
 * The project read is invalidated because it carries the rung, and the chat list because it shows
 * it.
 */
export function useSetPermissionMode(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (mode: PermissionMode) =>
      chatFetch<void>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}`, {
        method: "PATCH",
        body: JSON.stringify({ permission_mode: mode }),
      }),
    retry: false,
    // Shown at once and put back if the daemon refuses; the list's rung reads from the same fact.
    onMutate: async (mode) => {
      const projectKey = keys.chats.project(chatId);
      await queryClient.cancelQueries({ queryKey: projectKey, exact: true });
      const previous = queryClient.getQueryData<ChatProject>(projectKey);
      if (previous !== undefined) {
        queryClient.setQueryData<ChatProject>(projectKey, { ...previous, permission_mode: mode });
      }
      return { previous };
    },
    onError: (_error, _mode, context) => {
      if (context?.previous !== undefined) {
        queryClient.setQueryData<ChatProject>(keys.chats.project(chatId), context.previous);
      }
    },
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: keys.chats.project(chatId) });
      void queryClient.invalidateQueries({ queryKey: keys.chats.all });
    },
  });
}

/**
 * Wire the classifier hook in this conversation's project, which is what turns talk into tools.
 *
 * The same act the editor door offers before a pick-up, reached from the other side: there it is a
 * session that has a directory, here a conversation that was given one.
 */
export function useWireChatTools(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () =>
      chatFetch<void>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}/tools`, { method: "POST" }),
    retry: false,
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: keys.chats.project(chatId) });
    },
  });
}

/**
 * Materialize the project's pinned workflow bundle into this conversation's worktree.
 *
 * Always sends `confirm: true`: the daemon refuses anything else, and the window only reaches this
 * through a `ConfirmButton`.
 */
export function useSeedChatWorkflow(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () =>
      chatFetch<void>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}/workflow`, {
        method: "POST",
        body: JSON.stringify({ confirm: true }),
      }),
    retry: false,
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: keys.chats.project(chatId) });
    },
  });
}

/**
 * Say whether a held tool call may go ahead.
 *
 * A turn waits on this answer. The transcript is invalidated at once rather than on the next poll,
 * and a 404 (the question timed out, or the turn moved on) is not worth showing: the refetch shows
 * the question gone.
 */
export function useAnswerAsk(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ id, allow }: { id: string; allow: boolean }) =>
      chatFetch<void>(chatId, `/assistant/asks/${encodeURIComponent(id)}`, {
        method: "POST",
        body: JSON.stringify({ allow }),
      }),
    retry: false,
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: keys.chats.detail(chatId) });
    },
  });
}

/**
 * Stop a turn that is running.
 *
 * `POST /assistant/turns/{id}/stop`. The daemon first asks the live process to interrupt the
 * turn, which keeps the process, the session and the partial answer; if nothing answers within
 * about five seconds it falls back to the kill (`useKillTurn`). Either way the turn's row ends
 * `cancelled`.
 *
 * Both the transcript and the list are invalidated: the row becomes `cancelled`, and the list
 * carries the ordering and unread count.
 */
/**
 * Stop ONE agent of a running conversation — a subagent or a background shell — by the CLI's task
 * id, leaving the turn and every other agent to carry on. 404 when no turn is running to ask.
 */
export function useStopTask(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (taskId: string) =>
      chatFetch<{ stopped: string }>(
        chatId,
        `/assistant/chats/${encodeURIComponent(chatId)}/tasks/${encodeURIComponent(taskId)}/stop`,
        { method: "POST" },
      ),
    retry: false,
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: keys.chats.detail(chatId) });
      void queryClient.invalidateQueries({ queryKey: keys.chats.tasks(chatId) });
    },
  });
}

export function useStopTurn(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (turnId: number) =>
      chatFetch<{ stopped: string }>(chatId, `/assistant/turns/${turnId}/stop`, { method: "POST" }),
    retry: false,
    onSettled: () => refreshTail(queryClient, chatId),
  });
}

/**
 * End a turn and its process.
 *
 * `POST /runs/{id}/cancel`, because a turn IS a run. The daemon aborts the task, drops the guard
 * holding the conversation's turn slot and kills the process tree, so the next message starts cold.
 * For a turn that interrupting cannot reach.
 */
export function useKillTurn(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (turnId: number) => {
      const machine = chatMachineOf(chatId);
      const init = { method: "POST" };
      return machine === "here"
        ? apiText(`/runs/${turnId}/cancel`, init)
        : apiText(`/runs/${turnId}/cancel`, init, machine);
    },
    retry: false,
    onSettled: () => refreshTail(queryClient, chatId),
  });
}

/**
 * Say something INTO the turn that is running, instead of waiting behind it.
 *
 * The daemon writes the text to the live process and records it under that turn; with no
 * steerable turn it queues the text as a normal message, which is why the answer carries either
 * `said_now`, `turn_id` or `queued`.
 */
export function useSayNow(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (text: string) =>
      chatFetch<{ said_now?: boolean; turn_id?: number; queued?: boolean }>(
        chatId,
        `/assistant/chats/${encodeURIComponent(chatId)}/say-now`,
        { method: "POST", body: JSON.stringify({ text }) },
      ),
    retry: false,
    onSettled: () => refreshTail(queryClient, chatId),
  });
}

/**
 * Give a project's tools to the conversations continued out of it.
 *
 * Writes this daemon's classifier hook into the session's directory: a real change to a folder the
 * app does not own, hence a button press rather than automatic on pick-up. The session list is
 * invalidated on success so the row stops offering the fix.
 */
export function useWireIdeSessionTools() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (sessionId: string) =>
      apiFetch<void>(`/assistant/ide-sessions/${encodeURIComponent(sessionId)}/tools`, {
        method: "POST",
      }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.chats.ideSessions });
    },
  });
}

/**
 * Rename a conversation, change which model answers it, or both. `204`, so
 * no body.
 *
 * A brain change also drops the daemon's resumable session (the new model has not seen the earlier
 * turns), so the transcript is invalidated alongside the list: the next turn's `session_id` will
 * differ, which is the restart `marksBetween` draws.
 */
export function usePatchChat() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({
      chatId,
      title,
      brain,
      model,
      effort,
      fallback_model,
      extra_dirs,
      turn_budget_usd,
      agents,
      system_prompt,
      denied_tools,
    }: ChatPatch) =>
      chatFetch<void>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}`, {
        method: "PATCH",
        // `undefined` fields are dropped and `null` kept: the daemon reads absent as "leave alone"
        // and null as "clear".
        body: JSON.stringify({
          title,
          brain,
          model,
          effort,
          fallback_model,
          extra_dirs,
          turn_budget_usd,
          agents,
          system_prompt,
          denied_tools,
        }),
      }),
    retry: false,
    // A picker is a gesture with an answer on screen: the model and effort are written into every
    // cached chat list at once and put back if the daemon refuses.
    onMutate: ({ chatId, model, effort }) => {
      const touched = model !== undefined || effort !== undefined;
      const snapshot = touched
        ? queryClient.getQueriesData<unknown>({ queryKey: keys.chats.all })
        : [];
      for (const [key, data] of snapshot) {
        if (!Array.isArray(data)) continue;
        if (!data.some((item) => isChatSummary(item) && item.chat_id === chatId)) continue;
        queryClient.setQueryData(
          key,
          data.map((item) =>
            isChatSummary(item) && item.chat_id === chatId
              ? {
                  ...item,
                  ...(model !== undefined ? { model } : {}),
                  ...(effort !== undefined ? { effort } : {}),
                }
              : item,
          ),
        );
      }
      return { snapshot };
    },
    onError: (_error, _variables, context) => {
      for (const [key, data] of context?.snapshot ?? []) queryClient.setQueryData(key, data);
    },
    onSuccess: (_data, variables) => {
      void invalidateChatLists(queryClient);
      void queryClient.invalidateQueries({ queryKey: keys.chats.detail(variables.chatId) });
    },
  });
}

/**
 * Ask the local model to name this conversation from what has been said in
 * it so far. `204`, so no body — the new title is read back from the list or
 * the transcript's next fetch, not returned here.
 */
export function usePostChatTitle() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (chatId: string) =>
      chatFetch<void>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}/title`, { method: "POST" }),
    retry: false,
    onSuccess: () => {
      void invalidateChatLists(queryClient);
    },
  });
}

/**
 * Mark a conversation read. Takes no body; invalidates the list so the badge and the row's unread
 * count agree at once.
 */
export function usePostChatSeen() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (chatId: string) =>
      chatFetch<void>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}/seen`, { method: "POST" }),
    retry: false,
    onSuccess: () => {
      void invalidateChatLists(queryClient);
    },
  });
}

/**
 * The built-in tools a conversation can be told not to reach for.
 *
 * Asked of the daemon, not copied here: it is the list the daemon writes into the flag, and a copy
 * could drift and make a set restriction invisible and impossible to lift.
 */
export function useDeniableTools() {
  return useQuery({
    queryKey: keys.chats.tools,
    queryFn: () => apiFetch<{ tools: string[] }>("/assistant/tools"),
    // The list moves when the CLI does, which is not within a session.
    staleTime: Infinity,
  });
}

/**
 * Start this conversation's next turn on a fresh window — the app's `/compact`.
 *
 * What is said stays: the next turn is handed a short replay of the recent exchanges instead of the
 * grown context. The daemon also does this on its own past a threshold.
 */
export function useFreshContext() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (chatId: string) =>
      chatFetch<void>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}/fresh-context`, {
        method: "POST",
      }),
    retry: false,
    onSuccess: () => {
      void invalidateChatLists(queryClient);
    },
  });
}

/**
 * Start clean and tell the next turn nothing — the app's `/clear`.
 *
 * Nothing is deleted: every turn stays in the transcript, which draws a mark at the cut. Only what
 * the model is shown changes.
 */
export function useClearContext() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (chatId: string) =>
      chatFetch<void>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}/clear`, { method: "POST" }),
    retry: false,
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: keys.chats.all });
    },
  });
}

/**
 * Take a conversation off the list. Archive, never delete — every turn is a
 * billed run, and stays readable at `GET /assistant/chats/{chat_id}` after
 * this.
 */
export function useArchiveChat() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (chatId: string) =>
      chatFetch<void>(chatId, `/assistant/chats/${encodeURIComponent(chatId)}`, { method: "DELETE" }),
    retry: false,
    onSuccess: () => {
      void invalidateChatLists(queryClient);
    },
  });
}
