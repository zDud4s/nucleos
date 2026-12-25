-- reserved_capacity
-- Slots and verify gates a project keeps free from the others while it has demand. 0 reserves
-- nothing, so an existing project behaves as before.
ALTER TABLE autopilot_state ADD COLUMN reserved_slots INTEGER NOT NULL DEFAULT 0;
ALTER TABLE autopilot_state ADD COLUMN reserved_gates INTEGER NOT NULL DEFAULT 0;
