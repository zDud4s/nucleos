/**
 * Preview-only data for `GET /waiting/items` and `GET /waiting/handled`, ported from the approved
 * Waiting prototype and the contract fixture (`core/src/waiting/fixtures/items.json`). It is never
 * imported by production code: `preview/daemon.ts` answers with it so `scripts/preview-shots.mjs`
 * can draw the Waiting page without a daemon.
 */
import type { WaitingHandledEnvelope, WaitingHandledItem } from "../data/useWaitingItems";
import type { WaitingItem, WaitingItemsEnvelope } from "../data/waiting-items";

export const PREVIEW_WAITING_ITEMS: WaitingItem[] = [
  {
    id: "vcs:4411",
    type: "merge",
    type_label: "Merge",
    category: "other",
    queue: "git",
    group: { key: "nucleos", label: "nucleos" },
    project: "nucleos",
    source: "Git #4411",
    run: { id: 30988 },
    created_at: "2026-12-14T07:00:00Z",
    title: "Merge run-30988 changes the test map",
    summary: "Git #4411 · +2 tests, −1 in the test map",
    question: "Merge `run-30988` and change the test map?",
    cause: "The merge adds 2 tests and removes 1 from the map, so it is held for you.",
    impact: { text: "`run-30988` held; master unchanged", blocks: true },
    evidence: [
      {
        kind: "list",
        summary: "Test map: 2 added, 1 removed",
        rows: [
          { mark: "add", text: "`core::land::keeps_tag`" },
          { mark: "add", text: "`core::land::ff_only`" },
          { mark: "remove", text: "`core::land::legacy_merge`" },
        ],
      },
    ],
    choices: [
      { id: "merge", label: "Merge", past: "Merged", consequence: "run-30988 lands on master; the map updates.", tone: "affirm" },
      { id: "put_away", label: "Put away", past: "Put away", consequence: "The branch stays unmerged; nothing changes.", tone: "neutral" },
    ],
    answerable: false,
    reopenable: false,
    links: [
      { label: "Branch `run-30988` → master", target: { route: "/git/4411" } },
      { label: "Diff +61 −9", target: { route: "/git/4411" } },
      { label: "Run #30988", target: { route: "/runs/30988" } },
    ],
  },
  {
    id: "dec:d-1a2b",
    type: "gate_red",
    type_label: "Gate red",
    category: "decisions",
    queue: "decisions",
    group: { key: "arvores-autonomia", label: "arvores-autonomia" },
    project: "arvores-autonomia",
    source: "Leaf `S2-leaf-3`",
    node: { tree_id: "tree-arvores-1", node_id: "S2-leaf-3" },
    run: { id: 31006 },
    created_at: "2026-12-14T10:00:00Z",
    title: "Gate red after S2-leaf-3",
    summary: "3 tests failing",
    question: "Re-open `S2-leaf-3` to fix 3 failing tests?",
    cause: "The leaf closed, then the gate ran core.",
    impact: { text: "Tree paused at S2; 2 later leaves wait", blocks: true },
    evidence: [
      {
        kind: "list",
        summary: "3 of 412 tests failed",
        rows: [
          {
            mark: "fail",
            text: "`split_wait::parks_after_timeout`",
            note: "`split_wait.rs:214` · expected Running, got Parked (Timeout)",
            below: true,
          },
          { mark: "fail", text: "`wrap::wraps_nested_leaf`" },
          { mark: "fail", text: "`wrap::keeps_order`" },
        ],
      },
    ],
    choices: [
      {
        id: "reopen",
        label: "Re-open leaf",
        past: "Re-opened",
        consequence: "S2-leaf-3 restarts with the 3 failing tests as its brief.",
        tone: "affirm",
        is_proposal: true,
      },
    ],
    proposal: {
      choice_id: "reopen",
      quote: "a red gate reopens the leaf that caused it",
      source: { label: "arvores §S2", target: { route: "/specs/arvores-autonomia#s2" } },
    },
    answerable: true,
    answer_consequence: "Give the leaf a different instruction.",
    reopenable: true,
    links: [
      { label: "Gate log", target: { route: "/runs/31006", search: { tab: "gate" } } },
      { label: "Last steps", target: { route: "/runs/31006", search: { tab: "steps" } } },
      { label: "Run #31006", target: { route: "/runs/31006" } },
      { label: "Diff +142 −38", target: { route: "/runs/31006", search: { tab: "diff" } } },
    ],
  },
  {
    id: "dec:sq-quota-notch-7",
    type: "question",
    type_label: "Question",
    category: "decisions",
    queue: "decisions",
    group: { key: "quota-notch", label: "quota-notch" },
    project: "quota-notch",
    source: "Spec",
    created_at: "2026-12-13T12:00:00Z",
    title: "Should the notch show quota per provider or one total?",
    summary: "2 tasks parked on this answer",
    question: "Should the notch show quota per provider or as one total?",
    cause: "The spec names both options and nothing in it picks one.",
    impact: { text: "2 tasks parked on this answer", blocks: true },
    evidence: [
      {
        kind: "tradeoffs",
        cols: [
          {
            name: "Per provider",
            points: [
              { sign: "+", text: "Shows which provider is low" },
              { sign: "−", text: "Needs 3 lines at 800px" },
            ],
          },
          {
            name: "One total",
            points: [
              { sign: "+", text: "Fits the one line at 800px" },
              { sign: "−", text: "Hides which provider is low" },
            ],
          },
        ],
      },
    ],
    choices: [
      {
        id: "per_provider",
        label: "Per provider",
        past: "Answered",
        consequence: "Writes “per provider” into the spec; 2 parked tasks resume.",
        tone: "neutral",
      },
      {
        id: "one_total",
        label: "One total",
        past: "Answered",
        consequence: "Writes “one total” into the spec; 2 parked tasks resume.",
        tone: "neutral",
      },
    ],
    answerable: true,
    answer_consequence: "Write a different answer into the spec.",
    reopenable: true,
    links: [{ label: "Spec quota-notch §4.2", target: { route: "/specs/quota-notch#4-2" } }],
  },
  {
    id: "excl:14",
    type: "exclusion",
    type_label: "Exclusion",
    category: "other",
    queue: "exclusions",
    group: null,
    project: "Jobs",
    source: "Scheduler",
    created_at: "2026-12-11T12:00:00Z",
    title: "Keep jobs 14 and 15 apart",
    summary: "Jobs · both write shell/node_modules",
    question: "Keep jobs 14 and 15 from running together?",
    cause: "Both write `shell/node_modules`; job 15 would wait for 14.",
    impact: { text: "Not blocking; the jobs may collide meanwhile", blocks: false },
    evidence: [{ kind: "list", rows: [{ text: "#14 Nightly deps" }, { text: "#15 Shell gate" }] }],
    choices: [
      { id: "keep_apart", label: "Keep apart", past: "Kept apart", consequence: "Writes a rule: job 15 waits for 14.", tone: "affirm" },
      { id: "overlap", label: "Let them overlap", past: "Let overlap", consequence: "The jobs may overlap; no rule is written.", tone: "neutral" },
    ],
    answerable: false,
    reopenable: false,
    links: [
      { label: "Job #14", target: { route: "/jobs/14" } },
      { label: "Job #15", target: { route: "/jobs/15" } },
    ],
  },
  {
    id: "merge:7",
    type: "contacts",
    type_label: "Contacts",
    category: "other",
    queue: "merges",
    group: null,
    project: "Contacts",
    source: "Duplicate scan",
    created_at: "2026-12-11T12:00:00Z",
    title: "Merge “Ana Silva” and “Ana S.”",
    summary: "Contacts · same phone, two emails",
    question: "Merge these two contacts?",
    cause: "Both have the same phone number but different emails.",
    impact: { text: "Not blocking; both contacts stay until you decide", blocks: false },
    evidence: [
      {
        kind: "compare",
        names: ["Ana Silva", "Ana S."],
        tags: ["Kept", "Absorbed"],
        rows: [
          { k: "Email", a: "ana.silva@example.pt", b: "ana.s@example.com" },
          { k: "Phone", a: "+351 912 345 678", b: "+351 912 345 678" },
          { k: "Threads", a: "9", b: "4 (all shared)" },
        ],
      },
    ],
    choices: [
      { id: "merge", label: "Merge", past: "Merged", consequence: "Ana S. folds into Ana Silva; undo per address.", tone: "affirm" },
      { id: "different", label: "Different people", past: "Kept apart", consequence: "Both stay; this pair is not suggested again.", tone: "neutral" },
    ],
    answerable: false,
    reopenable: false,
    links: [
      { label: "Ana Silva", target: { route: "/contacts/ana-silva" } },
      { label: "Ana S.", target: { route: "/contacts/ana-s" } },
    ],
  },
  {
    id: "team:52",
    type: "email",
    type_label: "Email",
    category: "approvals",
    queue: "teamActions",
    group: null,
    project: "Docs team",
    source: "Team agent",
    created_at: "2026-12-14T09:00:00Z",
    title: "send_email to 14 subscribers",
    summary: "Release notes 0.9 · 14 recipients",
    question: "Send “Release notes 0.9” to 14 subscribers?",
    cause: "This team can only propose emails; sending needs your approval.",
    impact: { text: "Email held; nothing is sent until you decide", blocks: true },
    evidence: [
      {
        kind: "facts",
        rows: [
          { k: "Subject", v: "Release notes 0.9" },
          { k: "To", v: "14 subscribers on the Updates list" },
          { k: "Length", v: "312 words" },
          { k: "Opens", v: "“Version 0.9 brings faster gates, a calmer Waiting page and one new sidecar.”" },
        ],
      },
    ],
    choices: [
      { id: "send", label: "Send", past: "Sent", consequence: "The daemon sends it to all 14 on its next tick.", tone: "affirm" },
      { id: "dont_send", label: "Don't send", past: "Not sent", consequence: "The draft stays unsent; the team is told.", tone: "neutral" },
    ],
    answerable: false,
    reopenable: false,
    links: [
      { label: "Draft Release notes 0.9", target: { route: "/teams/docs/drafts/release-0-9" } },
      { label: "List Updates", target: { route: "/teams/docs/lists/updates" } },
    ],
  },
  {
    id: "dec:d-4c7e",
    type: "paths",
    type_label: "Paths",
    category: "decisions",
    queue: "decisions",
    group: { key: "arvores-autonomia", label: "arvores-autonomia" },
    project: "arvores-autonomia",
    source: "Leaf `S2-leaf-4`",
    node: { tree_id: "tree-arvores-1", node_id: "S2-leaf-4" },
    run: { id: 31011 },
    created_at: "2026-12-14T11:20:00Z",
    title: "Leaf changed 2 files outside its paths",
    summary: "2 files outside scripts/heavy.py",
    question: "Let `S2-leaf-4` keep changes to 2 extra files?",
    cause: "The leaf declared only `scripts/heavy.py` but also changed these two files.",
    impact: { text: "Leaf `S2-leaf-4` paused before its gate", blocks: true },
    evidence: [
      {
        kind: "files",
        summary: "2 files outside the declared paths",
        rows: [
          { text: "`core/src/tree_job/split_wait.rs`", add: "+40", del: "−3" },
          { text: "`core/src/tree_job/wrap.rs`", add: "+12", del: "−0" },
        ],
      },
    ],
    choices: [
      {
        id: "widen",
        label: "Widen paths",
        past: "Widened",
        consequence: "Both files join the leaf's paths; the gate goes on.",
        tone: "affirm",
        is_proposal: true,
      },
      { id: "revert", label: "Revert files", past: "Reverted", consequence: "The leaf is sent back to undo both changes.", tone: "neutral" },
    ],
    proposal: {
      choice_id: "widen",
      quote: "a leaf owns its declared paths; widening is the owner's",
      source: { label: "arvores §3.1", target: { route: "/specs/arvores-autonomia#3-1" } },
    },
    answerable: true,
    answer_consequence: "Give the leaf a different instruction.",
    reopenable: true,
    links: [
      { label: "Last steps", target: { route: "/runs/31011", search: { tab: "steps" } } },
      { label: "Node S2-leaf-4", target: { route: "/trees/arvores-autonomia/nodes/S2-leaf-4" } },
      { label: "Diff +52 −3", target: { route: "/runs/31011", search: { tab: "diff" } } },
    ],
  },
  {
    id: "wheel:9",
    type: "login",
    type_label: "Login",
    category: "approvals",
    queue: "wheel",
    group: { key: "nucleos", label: "nucleos" },
    project: "nucleos",
    source: "Run #31012",
    run: { id: 31012 },
    created_at: "2026-12-14T11:35:00Z",
    title: "Browser access: github.com/login",
    summary: "Run #31012 · login wall, profile work",
    question: "Sign in to github.com with the work profile?",
    cause: "The agent reached a login page while rotating a deploy token.",
    impact: { text: "Run #31012 paused at the login page", blocks: true },
    evidence: [
      {
        kind: "facts",
        rows: [
          { k: "Site", v: "github.com" },
          { k: "Page", v: "`/login?return_to=/settings/tokens`" },
          { k: "Profile", v: "work" },
          { k: "Task", v: "Rotate deploy token" },
        ],
      },
    ],
    choices: [
      { id: "sign_in", label: "Sign in", past: "Signed in", consequence: "You sign in here; the run resumes afterwards.", tone: "affirm" },
      { id: "block", label: "Block access", past: "Blocked", consequence: "The run loses browser access.", tone: "neutral" },
    ],
    answerable: false,
    reopenable: false,
    links: [
      { label: "Page github.com", target: { route: "/browser/github.com" } },
      { label: "Run #31012", target: { route: "/runs/31012" } },
    ],
  },
  {
    id: "prop:318",
    type: "push",
    type_label: "Push",
    category: "approvals",
    queue: "approvals",
    group: { key: "nucleos", label: "nucleos" },
    project: "nucleos",
    source: "Run #31006",
    run: { id: 31006 },
    created_at: "2026-12-14T11:48:00Z",
    title: "git push origin nucleos/run-31006",
    summary: "Push 3 commits to origin",
    question: "Push 3 commits to origin?",
    cause: "Pushing leaves this machine and is outside the run's grant, so the run paused.",
    impact: { text: "Run #31006 paused until you decide", blocks: true },
    evidence: [
      {
        kind: "commits",
        summary: "3 commits ahead of origin",
        rows: [
          { text: "Fix gate revert without proof", note: "`4f2a9c1`", add: "+96", del: "−31" },
          { text: "Add regression test for #906", note: "`b81d03e`", add: "+38", del: "−0" },
          { text: "Format tree_job after review", note: "`07c5e44`", add: "+8", del: "−7" },
        ],
      },
    ],
    choices: [
      { id: "push", label: "Push", past: "Pushed", consequence: "Pushes 3 commits and resumes the run.", tone: "affirm" },
      { id: "dont_push", label: "Don't push", past: "Not pushed", consequence: "The run continues without pushing.", tone: "neutral" },
    ],
    answerable: false,
    reopenable: false,
    links: [
      { label: "Last steps", target: { route: "/runs/31006", search: { tab: "steps" } } },
      { label: "Run #31006", target: { route: "/runs/31006" } },
      { label: "Branch `nucleos/run-31006`", target: { route: "/runs/31006", search: { tab: "diff" } } },
    ],
  },
];

/** The body of `GET /waiting/items`. */
export const PREVIEW_WAITING_ITEMS_ENVELOPE: WaitingItemsEnvelope = { v: 1, items: PREVIEW_WAITING_ITEMS };

/** Handled earlier today, newest first. Only `dec:` rows can be reopened. */
export const PREVIEW_WAITING_HANDLED: WaitingHandledItem[] = [
  {
    id: "dec:d-0f31",
    type: "gate_red",
    title: "Gate red after S1-leaf-2",
    past: "Re-opened",
    answered_at: "2026-12-14T08:40:00Z",
    group: { key: "arvores-autonomia", label: "arvores-autonomia" },
    reopenable: true,
  },
  {
    id: "prop:311",
    type: "push",
    title: "git push origin nucleos/run-30990",
    past: "Pushed",
    answered_at: "2026-12-14T08:12:00Z",
    group: { key: "nucleos", label: "nucleos" },
    reopenable: false,
  },
  {
    id: "team:49",
    type: "email",
    title: "send_email to 3 reviewers",
    past: "Not sent",
    answered_at: "2026-12-14T07:55:00Z",
    group: null,
    reopenable: false,
  },
];

/** The body of `GET /waiting/handled`, honouring `since` (RFC 3339) the way the daemon does. */
export function previewWaitingHandled(since: string | null): WaitingHandledEnvelope {
  const from = since === null ? Number.NEGATIVE_INFINITY : Date.parse(since);
  const items = PREVIEW_WAITING_HANDLED.filter((h) => Number.isNaN(from) || Date.parse(h.answered_at) >= from);
  return { v: 1, items: items.slice(0, 50) };
}
