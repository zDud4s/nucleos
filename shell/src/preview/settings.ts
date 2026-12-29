/**
 * The machine's settings documents for the preview: the schemas are the núcleo's own snapshots, so a
 * form photographed here is the form the owner gets, and the bodies are an install in use.
 */
import type { SchemaNode } from "../settings/schema";
import area from "../../../core/src/settings/snapshots/area.json";
import background from "../../../core/src/settings/snapshots/background.json";
import browser from "../../../core/src/settings/snapshots/browser.json";
import calendar from "../../../core/src/settings/snapshots/calendar.json";
import central from "../../../core/src/settings/snapshots/central.json";
import telegram from "../../../core/src/settings/snapshots/channels__telegram.json";
import commitPrefs from "../../../core/src/settings/snapshots/commit_prefs.json";
import council from "../../../core/src/settings/snapshots/council.json";
import devtime from "../../../core/src/settings/snapshots/devtime.json";
import email from "../../../core/src/settings/snapshots/email.json";
import git from "../../../core/src/settings/snapshots/git.json";
import github from "../../../core/src/settings/snapshots/github.json";
import keepAwake from "../../../core/src/settings/snapshots/keep_awake.json";
import machine from "../../../core/src/settings/snapshots/machine.json";
import models from "../../../core/src/settings/snapshots/models.json";
import router from "../../../core/src/settings/snapshots/router.json";
import verify from "../../../core/src/settings/snapshots/verify.json";
import voice from "../../../core/src/settings/snapshots/voice.json";
import web from "../../../core/src/settings/snapshots/web.json";

export interface PreviewSettingDoc {
  schema: SchemaNode;
  body: Record<string, unknown>;
  version: number;
}

/** A document over its schema's own defaults, the way the núcleo serves one. Version 0 is never written. */
function doc(snapshot: unknown, version = 0, written: Record<string, unknown> = {}): PreviewSettingDoc {
  const schema = snapshot as SchemaNode;
  const defaults = Object.fromEntries(
    Object.entries(schema.properties ?? {})
      .map(([key, node]) => [key, (node as { default?: unknown }).default] as const)
      .filter(([, value]) => value !== undefined),
  );
  return { schema, version, body: { ...defaults, ...written } };
}

/** A PUT stores the body and bumps the version, so a save in the preview reads back until a reload. */
export const PREVIEW_SETTINGS: Record<string, PreviewSettingDoc> = {
  email: doc(email, 3, {
    enabled: true,
    host: "imap.example.com",
    smtp_host: "smtp.example.com",
    username: "me@example.com",
    sent_mailbox: "Sent",
    notify_classes: ["urgent", "action"],
  }),
  account_pool: {
    version: 1,
    schema: {
      type: "object",
      properties: { max_claude_runs_per_hour: { type: "integer" }, max_claude_runs_per_day: { type: "integer" } },
    },
    body: { max_claude_runs_per_hour: 12, max_claude_runs_per_day: 0 },
  },
  machine: doc(machine, 1, { name: "Workstation" }),
  voice: doc(voice, 2, {
    enabled: true,
    cleanup_prompt: "Tidy the transcript. Keep the words; drop the ums.",
    hints: ["NucleOS", "worktree", "autopilot", "sidecar"],
  }),
  calendar: doc(calendar, 1, { default_tz: "Europe/Lisbon" }),
  web: doc(web, 1, { enabled: true, trusted_hosts: ["docs.rs", "developer.mozilla.org", "sqlite.org"] }),
  browser: doc(browser, 1, { enabled: true }),
  github: doc(github, 1, { enabled: true }),
  "channels/telegram": doc(telegram, 1, { topics_auto: true }),
  council: doc(council, 1, {
    chairman: { kind: "cloud", ref: "claude-opus-5-6" },
    members: [
      { kind: "cloud", ref: "claude-sonnet-5-6" },
      { kind: "local", ref: "qwen3:14b" },
    ],
  }),
  router: doc(router),
  models: doc(models, 4),
  verify: doc(verify),
  central: doc(central),
  keep_awake: doc(keepAwake, 1, { keep_awake_while_working: true }),
  background: doc(background),
  git: doc(git),
  commit_prefs: doc(commitPrefs),
  devtime: doc(devtime),
  area: doc(area),
};
