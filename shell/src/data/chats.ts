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
 * Chats, as hooks: the list, one conversation's transcript, and the seven
 * writes a person can make — send a message, open a conversation, rename it,
 * change its model, name it locally, mark it read, and archive it.
 *
 * Every shape below was read off `core/src/chats.rs`, `core/src/sessions.rs`
 * and the routes `core/src/http.rs` mounts under `/assistant`, field for
 * field. The pure decisions about a turn — merging, marking, counting — live
 * in `lib/turns.ts`; this file is the seam between those decisions and the
 * daemon.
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
   * Null is not "unknown" — it is *unpinned*, and it is the state that keeps
   * following the config after somebody edits it. The picker shows it by name
   * rather than as an empty selection, because a control that shows nothing
   * selected reads as broken.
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
   * Per turn and not per conversation — the CLI's flag bounds one invocation and the daemon spawns
   * one per turn. Ten turns at the ceiling cost ten times it, and the copy must say so.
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
   * How many of those another conversation put there rather than something you
   * asked. A subset of `waiting`, never a separate axis.
   *
   * Optional because a daemon older than the column sends no such key — and it
   * reads as zero, which is the honest answer for a daemon with no relays.
   */
  relayed_waiting?: number;
  /**
   * How many departments have said something here since this conversation was
   * last opened.
   *
   * Its own axis and NOT a subset of `waiting`, unlike `relayed_waiting`: a
   * notice is not a turn at all — nothing ran and nothing was spent — so it
   * cannot be a share of a count of turns.
   *
   * Optional because a daemon older than the column sends no such key, and it
   * reads as zero, which is the honest answer for a daemon with no departments
   * reporting.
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
   * The session a terminal standing in `cwd` could carry this conversation on
   * in, or `null` when the daemon itself would not resume it.
   *
   * Measured: `claude --resume <this>` from that directory really does continue
   * a conversation the daemon had. The way back was always there — nothing said
   * so, which made it a way back only somebody who reads the daemon could find.
   */
  session: string | null;
  /**
   * What this conversation may do without being asked.
   *
   * Beside the tools and not beside the title, because it is the same question
   * in the other direction: one says what this conversation CAN do, the other
   * what it will choose not to.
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
   * False means its directory has no classifier hook, and a conversation continued there runs on
   * the NucleOS MCP server alone — it cannot read a file, edit one, or run a command. The daemon
   * answers this by asking the same function the turn itself asks, so it is a promise and not a
   * guess. `useWireIdeSessionTools` is what turns a false into a true.
   */
  tools: boolean;
}

/**
 * A turn part way through: what it has written, and what it is doing.
 *
 * Distilled by the daemon rather than by this window. The CLI's stream carries
 * `content_block_delta`s, tool calls and transport events in a format the app
 * does not own and which changes without asking — so `runner.rs` reads it
 * beside the parse that pulls the final reply out, and what arrives here is
 * words.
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
   * One thing sets it: a subagent worked here, and its rows were dropped — a
   * different conversation, with a different model, that the owner never saw.
   * Drawn as a note and never as a bubble: attributing it to anybody would put
   * words on somebody who did not say them.
   */
  aside: boolean;
}

/**
 * What was said in an editor session, and whether that is all of it.
 *
 * `cut` is not decoration. The daemon reads these files from the recent end under two ceilings, and
 * two hundred messages back looks exactly like a conversation that had two hundred messages — so
 * without being told, a person scrolls up, finds the top, and reads it as the whole thing.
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
   * The largest window a model has, less the headroom the CLI keeps below it
   * before compacting. Past it there is nothing to resume INTO, and the
   * conversation is handed its last few exchanges instead.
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
 * `handed` is empty for every ordinary chat. It is non-empty only where a session picked up from
 * the editor was too large to resume: the daemon started a fresh context and put the verbatim tail
 * of the old one in front of it. Without this the window showed the whole editor conversation and
 * said nothing about how much of it the model actually has — which reads as "it remembers all of
 * this" and is false.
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
   * A conversation is read from its recent end and cut at a hundred turns, and until this existed
   * the cut was silent: the page simply did not have the first afternoon, and nothing said so.
   * `useOlderTurns` is what acts on it.
   *
   * It is about what the PAGE is holding, not about what the last read returned — see the note in
   * `useChatTranscript`, where a poll that reaches less far back than the cache does must not
   * un-answer a question an earlier page load already answered.
   */
  more: boolean;
  /**
   * What was said to this conversation while it was busy and has not been sent
   * yet, oldest first, each with the name it can be taken back by.
   *
   * Not turns and never drawn as ones: nothing has run, nothing is billed, and
   * a bubble that looked like a turn would be claiming a run that does not
   * exist. They leave this list by becoming turns, on their own.
   */
  queued: Waiting[];
  /**
   * What this conversation is waiting to be allowed to do, which is nearly
   * always nothing.
   *
   * A turn is HELD while one of these stands: the CLI is sitting on a hook call
   * and the model behind it, so answering is not a preference somebody gets to
   * at their leisure. It travels on the transcript because that is what polls at
   * a turn's own speed while a turn is live, which is exactly when one appears.
   */
  asks: Ask[];
  /**
   * What departments said in this conversation, oldest first. Empty for almost
   * every chat.
   *
   * A list of its own beside `turns` rather than folded into them, because a
   * notice is not a turn: nothing was asked, nothing ran, nothing was spent, and
   * there is no answer. The page interleaves the two by `created_at`, which is
   * the only place the two orders have to meet.
   */
  notices: ChatNotice[];
}

/**
 * One thing a department said in a conversation, shown and never answered.
 *
 * `from_agent_id` is the member of the department that said it and `team_run_id`
 * is the piece of work it belongs to. Both are drawn: a message from "the
 * marketing department" says less than one from its director, on the run that
 * was asked to write the launch post.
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
 * An id and not a position: the daemon sends the front of the queue while a
 * person is looking at it, so "the second one" means something different a
 * moment later — and taking one back by position would take back a message
 * nobody pointed at.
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
   * The distinction an empty list cannot draw: "nothing matches what you typed" and "there is
   * nowhere to look" look identical to a caller and are entirely different facts. Only the second
   * is worth a sentence.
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
   * The distinction is load-bearing and survives the wire: `undefined` is
   * dropped by `JSON.stringify` and the daemon reads its absence as "leave this
   * alone", while an explicit `null` is sent and read as the unpin. Passing
   * `null` where you meant "don't touch" silently resets somebody's choice.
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
   * Sending the whole set is what makes "who wins when two windows save at once" answerable: the
   * last writer does, and it is obvious. A patch that added one helper without naming the others
   * would need a rule nobody could see.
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
   * Per model, because they genuinely differ — `gpt-5.6-terra` takes an `ultra` that `gpt-5.5`
   * does not. Drawing the menu from one shared list would offer levels that die at spawn.
   */
  efforts: string[];
  /** Which agent CLI runs it. Absent means the Claude CLI. */
  runner?: string | null;
  /**
   * Whether this model declares tool calling. Absent or `null` means nobody has asked.
   *
   * Three states and not two, and the third is why this is drawn at all: `false` is worth
   * warning about, and absent is the ordinary state of every choice the daemon never
   * introspects. Treating absent as `false` would mark almost the whole menu.
   */
  tools?: boolean | null;
  /**
   * Whether this machine has this LOCAL model pulled. Absent or `null` wherever the question does
   * not apply, which is every route but `local`: a cloud model runs in somebody else's data centre
   * and a hosted one is fetched over HTTP, so neither is downloaded or not.
   *
   * Unlike `tools` above, `false` here is not a warning — it is an ordinary, actionable state. A
   * local model the daemon lists and this machine has yet to download is exactly the row somebody
   * wants to see, because seeing it is how they learn it can be had.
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
 * Polled at the fast cadence **in the background**, unlike almost every other
 * list in the app: this is also the sidebar's unread badge, on screen on
 * every page and not only on this one, and a badge that stops counting the
 * moment the window loses focus is a badge lying about what is waiting.
 * `keepPreviousData` for the ordinary reason a list gets it — a roster that
 * blanks on every refetch makes the page flicker once every three seconds.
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
 * Not polled. This changes when somebody edits `~/.nucleos/nucleos-models.yaml`, which
 * is not something that happens while a menu is open — and a picker that
 * reshuffles under the cursor is worse than one a reload fixes. `staleTime` of
 * an hour rather than `Infinity` so a daemon restart is eventually noticed
 * without the app being restarted too.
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
 * The daemon inserts a turn's row before the request that created it
 * returns, so a history read that overtakes that insert comes back without
 * it — and the message just sent would vanish from the page until the next
 * poll happened to land after the write. `merge` is what stops that: the
 * fresh read is combined with whatever is already in the cache, which is
 * where `useSendMessage` puts a turn the instant the daemon answers with its
 * id, well before the next scheduled fetch.
 *
 * Cadence is 1.5 s while any turn is live and 5 s once the conversation has
 * settled — never off, because a turn can land from a channel while this
 * window is simply sitting open on the conversation.
 *
 * Most polls are incremental: the page asks only for the turns past its
 * settled watermark (`?after=`), and `merge` keeps the rest as they were —
 * the same objects, so a settled turn is not rebuilt on every tick. A full
 * read still happens on the first load, after an invalidation (something
 * changed that the page knows about), when the incremental read says the
 * page fell too far behind, and every {@link TRANSCRIPT_FULL_READ_MS}, which
 * is what catches a settled turn changing under the page.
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
        // hole between the pieces, so this one is read in full. So is an incremental answer that
        // carries no turns at all (an empty 204, a daemon or stub that does not know `?after=`):
        // throwing on it would leave the page on its last read until the next full one, and a
        // turn that landed meanwhile would not be drawn.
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
      // `more` is about the oldest turn the PAGE holds, and this read only ever asks about the
      // recent hundred. Once somebody has fetched a page above that, every subsequent poll would
      // otherwise answer "yes, there is more" about a boundary that has already been walked past —
      // and the button to walk past it would never go away. Where the cache reaches further back
      // than this read did, the last page load's answer is the current one.
      const reachesFurther =
        turns.length > 0 && fresh.length > 0 && turns[0].id < fresh[0].id;
      // Defaulted rather than trusted, exactly as the turn fields are: a daemon older than the
      // column answers with turns and no `handed`, and a conversation that will not draw over a
      // missing field is a worse answer than one that draws without the note.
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
 * The open conversation's poll cadence: `POLL.turn` while a turn is live, `POLL.queue` once it has
 * settled. Never off, because nothing else tells an open conversation about a turn that arrives from
 * outside the shell (IDE, a messaging channel, the autopilot) — the list poll only refreshes the list, it does
 * not invalidate this query — but a settled conversation does not need the 3 s `POLL.fast`.
 */
export function conversationInterval(turnLive: boolean): number {
  return turnLive ? POLL.turn : POLL.queue;
}

/**
 * The page of turns above the one the transcript is holding.
 *
 * A mutation and not a query, because it is a gesture: somebody presses "earlier turns" and the
 * conversation grows upwards. There is no key it could be cached under that would not also have to
 * encode how many times it had been pressed.
 *
 * It writes into the transcript's own cache rather than holding a list beside it, and that works
 * because of `merge`: the poll keeps anything the cache has that the daemon's read did not return,
 * which is exactly what an older page is. So the pressed-open history survives every tick without
 * a second store to keep in step.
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
 * `enabled` and not an eager read: the transcript deliberately arrives without these — see the
 * daemon's `ToolCall::result` — and fetching them for forty turns nobody has opened would undo the
 * whole reason they were split off.
 *
 * Never polled and never stale. A settled turn's tool answers are a record of something that has
 * already happened; there is no version of them that arrives later.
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
 * The palette's own matching is over titles, which is the right first answer and a useless second
 * one: a title is a summary a model wrote, and what people come back for is a sentence.
 *
 * Two characters before it asks anything. One is every conversation in the database, and the
 * daemon would do the work of finding them so that a list could throw all but forty away.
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
 * Reports what startup resolved and cannot change without a daemon restart,
 * so this is read once and never polled — a live probe would be a second,
 * differently-timed opinion about a fact that is already settled.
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
   * `done` and `failed` are both "not running" and stay apart, because a window that
   * collapsed them would either swallow the reason a download failed or leave a
   * spinner up after one that worked.
   */
  state: "running" | "done" | "failed";
  /** Ollama's own word for what it is doing — `pulling manifest`, `success`. */
  status: string;
  /**
   * `null` until something has said how big the download is, which is the whole of
   * the opening frame. Not `0`: a bar sitting at zero says a download is stuck, and
   * one that has not started measuring itself is not.
   */
  percent: number | null;
  /** What Ollama said, on `failed`, and `null` otherwise. */
  error: string | null;
}

/**
 * How a download of a local model is going, or `null` if this daemon has not been
 * asked to fetch anything since it started.
 *
 * `null` and not `undefined`: the daemon answers `204` there, which {@link apiFetch}
 * turns into `undefined`, and react-query treats an `undefined` result as a query
 * that failed to produce data. It is mapped here rather than at every reader.
 *
 * Polled only while something is running. `POLL.fast` is the cadence for "the state
 * of the machine right now", which is what a download in progress is; a settled
 * result does not move again until somebody starts another one, and that somebody
 * goes through {@link usePullLocalModel}, which invalidates this.
 */
export function useLocalPull() {
  return useQuery({
    queryKey: keys.chats.localPull,
    queryFn: async ({ client }) => {
      const before = client.getQueryData<LocalPull | null>(keys.chats.localPull);
      const pull = (await apiFetch<LocalPull | undefined>("/assistant/local-model/pull")) ?? null;
      // The one moment the menu became wrong: a model it listed as missing is now
      // on the disk. Fired on the TRANSITION and not on every read of a finished
      // download, so a page opened long after the fact does not refetch the
      // catalogue for news it already has.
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
 * `fit` is four-valued and `unknown` is not a failure to handle away: the size
 * comes from a public registry on the far side of the internet, and a window that
 * turned "could not ask" into "will not run" would refuse a working model every
 * time the network hiccuped. Everything downstream treats `unknown` as permission,
 * not as a verdict.
 *
 * `enabled` is what keeps this from being asked for every row in the menu. Only a
 * model this machine does NOT have has an unanswered question here — for one it
 * already has, the size is on disk and the download button is not there.
 *
 * No `refetchInterval`: a model's size and this machine's memory do not move. This
 * is the settled one of the three local-model queries.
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
 * The daemon answers the moment the download STARTS, not when it finishes — it
 * finishes in minutes — so the answer is the first frame of progress and never a
 * completion. What tells somebody it is done is {@link useLocalPull}.
 *
 * `retry: false`, like every mutation here: a refusal is semantic — the catalogue
 * does not name that model, or a download is already running — and asking twice
 * gets the same answer. The models query is invalidated on success only when the
 * download itself completes, which this hook cannot know; the reader that polls is
 * what refreshes the menu, so a model that has just arrived stops being marked as
 * missing.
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
 * `enabled` rather than always-on: this is offered only from the "new
 * conversation" picker, and asking for it on every visit to this page would
 * be a directory scan nobody is looking at.
 */
export function useIdeSessions(enabled: boolean, watch = false) {
  return useQuery({
    queryKey: keys.chats.ideSessions,
    queryFn: () => apiFetch<IdeSession[]>("/assistant/ide-sessions"),
    enabled,
    // The daemon re-reads the CLI's own store on every request, deliberately uncached, because it
    // changes whenever a session is typed into. That made the DATA live and left the window showing
    // a photograph: whichever sessions existed at the moment the door was opened, forever.
    //
    // `POLL.fast` is the cadence for "the state of the machine right now", which is what a
    // conversation somebody is in the middle of having is.
    //
    // Opt-in, because the two callers want different things from the same list. The editor door is
    // watching conversations that may be happening; the project form wants the directories in it as
    // suggestions, and a list of folders does not need re-reading every three seconds.
    refetchInterval: watch ? POLL.fast : false,
  });
}

/**
 * Where this conversation runs, and whether that gives it tools.
 *
 * Not polled: it changes when somebody changes it — points the conversation at a project, or wires
 * that project's hook — and both of those are mutations in this window that invalidate it. A timer
 * would be re-stating a filesystem to itself.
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
 * `enabled` because this is asked on hover and never on load: the transcript is
 * polled every second and a half while a turn is live, and a chain is read when
 * somebody actually wants one. Fetching it for every relayed turn on every poll
 * would pay a query per turn to answer a question almost nobody asks.
 *
 * `staleTime: Infinity` because a chain cannot change. It is the history of one
 * turn, and history does not get rewritten — so once fetched, hovering again
 * costs nothing.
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
 * `chatId` is the DESTINATION, matching the daemon's route and every other
 * `/assistant/chats/{id}/...` call in this file. The source is derived from the
 * turn, because a turn belongs to exactly one conversation and sending it twice
 * would be inviting the two to disagree.
 *
 * Both sides are invalidated on success and neither is optimistic. The
 * destination gains a turn this window did not write and cannot predict the id
 * of; the sender gains a `relayed_to` entry only if the daemon actually admitted
 * the hop, which it may not — a cycle, a chain too deep, an owner who has walked
 * away. Drawing either before the answer would be drawing a message that may
 * never have left.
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
 * A relay needs the source turn in the destination's own database, which a turn on a different
 * machine is not, and the daemons do not talk to each other. So the shell, which already holds the
 * text, sends it to the destination as an ordinary message under a header saying where it came
 * from. No agent hop is involved, hence no relay chain, cycle or depth to guard, and nothing is
 * recorded on the source. Not optimistic: the destination may be busy or gone, and a bubble drawn
 * for a message that never left would be a lie.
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
 * Read on the request rather than held, matching the daemon's own posture: the store is
 * the CLI's and changes whenever a session is typed into, so anything kept here would be
 * a second copy of somebody else's truth. Not polled — opening a conversation is a click,
 * not a queue — but the key does sit under `keys.chats.all`, so a mutation in this
 * conversation refetches it, which is the direction that stays right.
 */
export function useIdeConversation(sessionId: string | null, watch = false) {
  return useQuery({
    queryKey: keys.chats.ideSession(sessionId ?? ""),
    queryFn: () =>
      apiFetch<Conversation>(`/assistant/ide-sessions/${encodeURIComponent(sessionId ?? "")}`),
    enabled: sessionId !== null,
    // Opt-in, because the two callers are asking different questions. The editor door is looking at
    // a conversation that may be happening right now and wants to see it move; a conversation that
    // was already picked up is showing where it CAME from, which is settled — polling that would be
    // re-reading somebody's history every few seconds to watch it not change.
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
 * On demand and never polled, and `enabled` is what makes that true: this walks
 * a working tree, and re-asking it on a timer would do that in the background
 * forever for a panel nobody has opened. Not cached beyond the open either —
 * `staleTime: 0` — because the answer changes the moment the conversation does
 * anything, and a stale diff is a worse answer than a slow one.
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
 * `turn_id` comes back before the turn has answered, and is written straight
 * into the transcript's cache as a live turn — `asked` is what was just
 * typed, everything else is unknown until the next read. That optimistic
 * entry is what `useChatTranscript`'s `merge` protects from a history read
 * that has not caught up with it yet.
 */
export function useSendMessage(chatId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ text, images, idempotencyKey }: { text: string; images: Attachment[] } & IdempotentCall) =>
      // `wait_if_busy` is what turns the old 409 into a place in the queue. A person looking at the
      // window would rather their words were kept than be told no and handed back an empty box —
      // a channel sidecar, which gives up on a turn after a timeout, would rather be refused,
      // and so it does not ask.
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
    // Drawn before the daemon answers: a person who pressed Send is looking at the box, and a
    // bubble that waits for the POST reads as the shell not having heard. The id is far above any
    // real one so `merge` sorts it last; `onSuccess` swaps in the real id and `onError` removes it.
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
      // Kept rather than sent: there is no turn to draw, and inventing one would put a bubble on
      // screen for a run that does not exist. The placeholder goes, and the transcript's own read
      // carries what is waiting.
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
      // A turn started: drawn at once under its real id, as `useSendMessage` swaps its placeholder
      // in, with the line as typed for `asked`. Not before the answer, because only the daemon
      // knows whether a line is a turn at all (a card or a control draws none). The daemon's own
      // row, once read, wins on the shared id. Queued (no id): the transcript read carries it.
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
        // This window's clock and not the daemon's, because the daemon has not answered yet and
        // this row is gone the moment it does. What it has to be right about is "just now", and
        // for the second and a half this bubble exists both clocks agree about that. It also
        // decides where the bubble sits among a department's reports, and a few milliseconds of
        // skew cannot reorder anything there because nothing else landed in them.
        createdAt: new Date().toISOString(),
        // Not the pictures that were just sent: those are on disk under names only the daemon
        // knows, because it names them after the turn's own id. They arrive with the next read,
        // which is a beat later — and a wrong guess at a path would draw a broken image instead.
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
 * A `Transcript`, because that is what this key holds. It used to hold a bare array, and writing
 * the old shape does not fail a type check — `setQueryData` is TOLD the type — it fails at runtime
 * inside `merge`. What is handed, queued, asked and noticed is carried through untouched: none of
 * it is this write's business, and dropping any would blank a part of the page on every send (an
 * ask blanked here would take the answer buttons off the screen while the turn behind them waited).
 * `more` is carried too: a send must not take "earlier turns" away in the middle of reading back.
 * With no cached transcript there is nothing to remove from, so a removal writes nothing.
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
 * The transcript is REFETCHED and not invalidated: an invalidation makes the next read a full one
 * (see `useChatTranscript`), whereas a refetch keeps it incremental — only the turns past the
 * settled watermark. So the list is invalidated with the open conversation's own detail left out,
 * since `keys.chats.all` is a prefix of it. The list's "thinking…" reading and its `waiting` count
 * depend on this conversation's state, and a three-second wait for the badge to agree reads as
 * the shell not having noticed yet.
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
 * The page with nothing open is a box you type into, the way every chat application's front door
 * works — so "which model, then Start, then find the box, then type" had to collapse into typing.
 * Two requests, because the daemon has two routes and neither knows about the other: the id has to
 * exist before anything can be said into it.
 *
 * Not a wrapper over the two hooks below. `useSendMessage` closes over a chat id at render time,
 * and the id this needs does not exist until halfway through its own call.
 *
 * A failure between the two leaves an empty conversation open and the words unsent. That is the
 * honest outcome and it is visible — the list gains a row, the box keeps what was typed — where
 * silently deleting the conversation would destroy a billed object to tidy up a screen.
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
       * Here rather than in a hook of its own, because continuing one is not a different
       * gesture: you open a conversation by saying something to it, and this says which
       * conversation. The window that offers it draws the editor session in the same shape as
       * a chat and lets the first message be the thing that brings it here — so a second hook
       * would be a second way to do one thing.
       */
      continueSession?: string;
      /**
       * What the conversation may do without asking, from its first message.
       *
       * On the opening call for the model's reason — there is nothing to PATCH until it returns —
       * and it matters more here than it does for the model: without it the only way to reach a
       * rung is to send one message on `auto` and change it afterwards, which is one message too
       * late for `plan`, the rung people reach for BEFORE letting an agent near a codebase.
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
      // The model travels on the opening call rather than as a PATCH afterwards.
      // There is no conversation to PATCH until this returns, and correcting one a
      // round trip later is visible — and wrong if the second call fails. It also
      // carries the brain, which the daemon derives from the choice.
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
 * `undefined` is the daemon's `204`: nothing is writing. That covers a turn
 * that has ended and a turn this daemon never started, and it is never "the
 * turn said nothing" — so the caller falls back to saying it is thinking,
 * rather than drawing an answer of no words.
 *
 * Enabled only while the turn is live, which is also what stops the poll: a
 * turn that has landed has its answer in the transcript, and asking after it
 * would be asking the daemon to describe something it has already forgotten.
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
 * `null` means no mention is being typed and nothing is asked at all — the query is disabled rather
 * than fired with an empty string, because those are different questions and only one of them is
 * worth a request.
 *
 * Previous data is kept while the next keystroke resolves. Without it the list empties and refills
 * on every letter, which reads as flickering rather than as narrowing.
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
    // A checkout does not change between keystrokes. Re-walking it for a query already asked would
    // be a directory walk to learn nothing.
    staleTime: 10_000,
    retry: false,
  });
}

/**
 * The slash commands available before there is a conversation, narrowed by what has been typed.
 *
 * The front door's own, because there is no chat id to ask about yet. It answers with the personal
 * commands and the installed plugins' — the ones that will still be true after the first message —
 * and never a project's, which belong to a directory this conversation does not have.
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
 * `null` disables it, exactly as the file completion does: no command is being typed, so nothing is
 * asked. No `rooted` in the answer — a conversation with no directory still has the person's own
 * commands and every installed plugin's, so there is no "nowhere to look" to report.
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
    // Short, not zero: a command is a file somebody may have just written, and a picker that needed
    // a restart to notice it is a picker people stop trusting. Ten seconds is long enough to spare
    // the disk between keystrokes and short enough that a new command shows up while you look.
    staleTime: 10_000,
    retry: false,
  });
}

/**
 * Takes a message back off the queue before it is sent.
 *
 * A 404 is not an error worth showing: it means the daemon sent that message a moment before the
 * click landed, which is a race a person loses harmlessly. Either way the transcript is asked
 * again, and either way what is on screen becomes true.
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
 * The only way a conversation opened here ever gets tools. The daemon refuses a path that is not an
 * absolute directory, so a typo comes back as a refusal rather than as a conversation that looks
 * fine until somebody asks it to read a file.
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
 * A state and not a per-turn choice, because that is the shape the gesture has:
 * somebody says "plan this", reads it, then says "go". Two turns, one decision,
 * held between them. The turn that is already running keeps the rung it started
 * on — the daemon snapshots it — so this always means the NEXT message.
 *
 * The project read is invalidated because it carries the rung, and the chat list
 * because a conversation that will not act is a different thing to be looking at.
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
    // Shown at once and put back if the daemon refuses: a picker that waits for the round trip
    // reads as not having heard the click, and the list's rung reads from the same fact.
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
 * There is a turn waiting on this answer, which stands as long as its CLI lives
 * and is refused by the daemon only when that window closes — so the transcript is
 * invalidated at once rather than on the next poll, and a 404 (the question
 * timed out, or the turn moved on) is not worth showing: the refetch that
 * follows says so by the question no longer being there.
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
 * Both the transcript and the list are invalidated: the turn's row becomes
 * `cancelled`, and the list carries the ordering and the unread count, which
 * both move when a turn stops moving.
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
 * End a turn and its process the old way.
 *
 * `POST /runs/{id}/cancel`, because a turn IS a run. The daemon aborts the task, which drops the
 * guard that holds the conversation's turn slot and kills the process tree, so the next message
 * starts cold. It is what Stop used to be, kept for a turn that interrupting cannot reach.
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
 * Writes this daemon's classifier hook into the directory the session was had
 * in — a real change to a folder the app does not own, which is why it is a
 * button somebody presses rather than something that happens on pick-up.
 *
 * The session list is invalidated on success because that is where the answer
 * shows: the row stops offering to fix what is now fixed.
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
 * A brain change also drops the daemon's resumable session for this
 * conversation — the model taking over has not seen the turns the other one
 * answered — so the transcript is invalidated alongside the list: the next
 * turn's `session_id` will differ from the one before it, which is exactly
 * the restart `marksBetween` draws.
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
        // `undefined` fields are dropped here and `null` fields are kept, which is
        // exactly the difference the daemon reads: absent leaves a value alone,
        // null clears it. Building this object by hand instead would lose that.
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
 * Mark a conversation read. Takes no body, and is invalidated into the list
 * so the badge and this row's own unread count both agree with the click
 * that caused them, rather than waiting for the next poll tick.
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
 * Asked of the daemon rather than written out here. There is exactly one list and it is the one the
 * daemon writes into the flag; a second copy in the window would offer a name the door refuses, or
 * stop offering one the daemon can still deny — so a restriction somebody set becomes invisible and
 * impossible to lift.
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
 * What is said stays: the next turn is handed a short replay of the recent exchanges instead of a
 * context that has grown to a hundred thousand tokens. The daemon already did this on its own past
 * a threshold; this is asking for it before the bill arrives.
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
 * The stronger of the two. Nothing is deleted: every turn stays in the transcript, and the
 * transcript draws a mark where the cut is. What changes is what the model is shown.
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
