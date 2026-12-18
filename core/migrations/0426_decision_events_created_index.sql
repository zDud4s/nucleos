-- The detector scans `decision.created` events past a persisted cursor (`detector_scan`) instead of
-- joining every decision to its last event. This partial index serves that range scan.
CREATE INDEX decision_events_created ON decision_events (seq) WHERE event = 'decision.created';
