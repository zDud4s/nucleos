-- The argv of each unit that failed in the gate that went red (JSON array of arrays), so the
-- recheck and the bisect probes are judged against what actually failed.
ALTER TABLE postgate_state ADD COLUMN red_commands TEXT;
