-- The `failed` count of `GET /channels` (`channels::outbox::counts`):
-- `channel = ? AND state = 'failed' AND settled_at >= ?`. `channel_outbox_settled` is keyed on
-- `settled_at` alone, so the count walked every settled row of every channel in the window and
-- filtered the rest. This index answers it from its own range.
CREATE INDEX channel_outbox_failed ON channel_outbox (channel, state, settled_at);
