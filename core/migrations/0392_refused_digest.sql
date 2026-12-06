-- The hourly digest of refused actions: when the last one was sent and the last proposal id it
-- covered. A NULL cursor reads as `proposal_cursor`, so history is not counted.
ALTER TABLE channel_routing_state ADD COLUMN refused_digest_at TEXT;
ALTER TABLE channel_routing_state ADD COLUMN refused_digest_cursor INTEGER;
