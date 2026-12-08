-- §spec 2026-11-28-limites-auto-capacidade-design: each concurrency number gets a mode. `fixed`
-- (the default, so every existing install keeps its behaviour) uses the number as is; `auto` makes
-- the number the floor of a value the daemon floats up to the hardware ceiling while the broker's
-- headroom.json reports slack (execution/capacity_auto.rs).
ALTER TABLE autopilot_global ADD COLUMN max_concurrent_slots_mode TEXT NOT NULL DEFAULT 'fixed'
    CHECK (max_concurrent_slots_mode IN ('fixed', 'auto'));
ALTER TABLE autopilot_global ADD COLUMN max_concurrent_total_mode TEXT NOT NULL DEFAULT 'fixed'
    CHECK (max_concurrent_total_mode IN ('fixed', 'auto'));
ALTER TABLE autopilot_state ADD COLUMN max_concurrent_slots_mode TEXT NOT NULL DEFAULT 'fixed'
    CHECK (max_concurrent_slots_mode IN ('fixed', 'auto'));
-- The wave worker cap was the constant wave::MAX_WORKERS (4); it becomes a setting with that
-- default so it can carry a mode like the others.
ALTER TABLE autopilot_global ADD COLUMN max_wave_workers INTEGER NOT NULL DEFAULT 4
    CHECK (max_wave_workers >= 1);
ALTER TABLE autopilot_global ADD COLUMN max_wave_workers_mode TEXT NOT NULL DEFAULT 'fixed'
    CHECK (max_wave_workers_mode IN ('fixed', 'auto'));
