import { fieldLabel } from "./schema";
import type { SettingsGroup } from "./FieldNode";

/** Names whose capitals `fieldLabel` cannot guess. */
const LABELS: Record<string, string> = { github: "GitHub", central: "Clones", machine: "This machine", verify: "Verification", commit_prefs: "Commits", devtime: "Dev time" };

/** The documents that reach something outside the daemon; every other one is about how the daemon runs. */
const CONNECTIONS: readonly string[] = ["email", "calendar", "voice", "web", "browser", "github"];

/** A document's name for the eye: `channels/telegram` is "Telegram", `keep_awake` is "Keep awake". */
export function documentLabel(name: string): string {
  return LABELS[name] ?? fieldLabel(name.slice(name.lastIndexOf("/") + 1));
}

export function isConnection(name: string): boolean {
  return CONNECTIONS.includes(name) || name.startsWith("channels/");
}

/**
 * How the longer machine documents split into titled groups on the settings page. A field no group names
 * still shows (see `SettingsGroup`), so a newer daemon's extra field is never lost.
 */
export const DOCUMENT_GROUPS: Readonly<Record<string, readonly SettingsGroup[]>> = {
  email: [
    { fields: ["enabled"] },
    { title: "Mailbox", fields: ["username", "mailbox", "sent_mailbox"] },
    { title: "Servers", fields: ["host", "port", "smtp_host", "smtp_port"] },
    { title: "Checking", fields: ["poll_interval_secs", "digest_hour_utc", "retain_bodies_days", "notify_classes"] },
  ],
  voice: [
    { fields: ["enabled"] },
    { title: "Hotkeys", fields: ["hotkey", "memo_hotkey", "conversation_hotkey", "capture_hotkey"] },
    { title: "Cleanup", fields: ["cleanup_model", "cleanup_prompt", "hints"] },
    { title: "Spoken commands", fields: ["confirm_words", "closing_words", "discard_phrase", "router_confidence_percent"] },
    { title: "Speech engines", fields: ["stt_command", "stt_url", "tts_command", "tts_url"] },
    { title: "Limits", fields: ["retain_dictations_days", "max_capture_seconds", "max_body_bytes"] },
  ],
  calendar: [
    { title: "Working hours", fields: ["default_tz", "working_hours_start", "working_hours_end", "working_weekdays"] },
    { title: "Suggestions", fields: ["propose_time_for_actions"] },
  ],
  web: [
    { fields: ["enabled"] },
    { title: "Search", fields: ["pillar_search_enabled", "provider", "searxng_url"] },
    { title: "Trust", fields: ["trusted_hosts"] },
    { title: "Limits", fields: ["fetch_timeout_seconds", "max_page_bytes", "retain_pages_days"] },
  ],
  browser: [
    { fields: ["enabled"] },
    { title: "Limits", fields: ["max_sessions", "max_profiles", "load_timeout_seconds", "cache_size_mb", "disk_budget_mb"] },
  ],
  models: [
    { title: "Runners", fields: ["primary_runner", "claude_model", "codex_model"] },
    {
      title: "Roles",
      fields: ["plan_model", "review_model", "resolve_model", "resolve_effort", "utility_model", "hosted_assistant_model", "voice_cleanup_model", "embedding_model"],
    },
    { title: "Local", fields: ["local_engine", "local_base_url", "local_context_tokens", "local_assistant_model", "local_triage_model"] },
    { title: "Prices", fields: ["auto_refresh_prices", "prices_as_of", "model_prices"] },
  ],
  verify: [
    { title: "Queue", fields: ["capacity", "max_concurrent_units", "aging_seconds", "bypass_after_seconds", "bypass_window_seconds"] },
    { title: "Limits", fields: ["unit_timeout_seconds", "stall_window_seconds", "cache_days", "disk_cap_gb"] },
    { title: "Broker", fields: ["broker_prefix"] },
  ],
  devtime: [
    { fields: ["enabled"] },
    { title: "Reading", fields: ["projects_dir", "cycle_seconds", "idle_minutes", "retention_days"] },
    { title: "Parse failures", fields: ["parse_failure_amber_rate", "parse_failure_min_lines"] },
  ],
};
