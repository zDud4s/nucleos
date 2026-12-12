-- A run whose telemetry the batched writer (`telemetry_writer`) had to drop under backpressure.
-- `shadow_decisions` feeds the `shadow_readiness` gate, so a run with a lost decision or outcome is
-- flagged here and readiness must not count it as evidence ("telemetria incompleta").
--
-- DDL only: 0 = complete (every existing run), 1 = at least one telemetry item was dropped.
ALTER TABLE runs ADD COLUMN telemetry_incomplete INTEGER NOT NULL DEFAULT 0;
