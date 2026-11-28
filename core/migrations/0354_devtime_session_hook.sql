-- Opt-in of the devtime SessionStart delivery, per rostered project. Off until the owner turns it on.
ALTER TABLE autopilot_state ADD COLUMN devtime_session_hook INTEGER NOT NULL DEFAULT 0;
