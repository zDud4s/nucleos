-- Per-project switch for `POST /hooks/devtime-summary` (ticket #408). Off by default.
ALTER TABLE autopilot_state ADD COLUMN devtime_summary_enabled INTEGER NOT NULL DEFAULT 0;
