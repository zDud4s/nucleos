-- Auto-close by answer check (rules 2 and 4 of the question auto-close design).
-- `specs.classify_pending`: the scan marks a changed spec; rule 2 consumes the mark.
-- `spec_questions.section_hash`: hash of the spec section whose quote closed the question, kept across a
-- reopen so the question is reclassified only when that section changed.
-- `spec_questions.suggestion`: the quote a SUPERSEDED verdict proposes; the question stays open.
-- `answer_check_settings`: the phase switches (mode shadow|live, rule4 on|off, daily cap).
ALTER TABLE specs ADD COLUMN classify_pending INTEGER NOT NULL DEFAULT 0;
ALTER TABLE spec_questions ADD COLUMN section_hash TEXT;
ALTER TABLE spec_questions ADD COLUMN suggestion TEXT;
CREATE TABLE answer_check_settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
