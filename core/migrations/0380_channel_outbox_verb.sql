-- The verb of an outbound row that `action`'s CHECK does not admit.
--
-- A topic creation is stored as `action = 'answer_action'` (the immediate lane it travels in) with
-- `verb = 'create_topic'`, so readers take `COALESCE(verb, action)`. An added column keeps this
-- migration DDL only: widening the CHECK would mean rebuilding the table and copying its rows.
ALTER TABLE channel_outbox ADD COLUMN verb TEXT CHECK (verb IS NULL OR verb IN ('create_topic'));
