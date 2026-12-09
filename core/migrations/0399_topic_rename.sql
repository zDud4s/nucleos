-- Renaming a category topic in place.
--
-- `verb_ext` holds an outbound verb neither `action`'s CHECK nor `verb`'s admits (see 0380): a
-- rename is stored as `action = 'answer_action'` with `verb_ext = 'rename_topic'`, and readers take
-- `COALESCE(verb_ext, verb, action)`. Added columns keep this migration DDL only.
--
-- `rename_failure` is the cause the last rename of a topic failed with, already told to the owner:
-- the same cause is not told twice, across restarts too. Cleared by a successful rename.
ALTER TABLE channel_outbox ADD COLUMN verb_ext TEXT
    CHECK (verb_ext IS NULL OR verb_ext IN ('rename_topic'));
ALTER TABLE channel_topics ADD COLUMN rename_failure TEXT;
