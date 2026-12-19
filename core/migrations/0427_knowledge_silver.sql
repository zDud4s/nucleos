-- Silver schema (F1 of the knowledge layers): two optional columns on `knowledge`.
--
-- `enforced_by`: the test or invariant that guards a decision. `approval`: 'owner' | 'verified'.
-- Both NULL for every existing row. DDL only, and no CHECK: the vocabularies are Rust constants
-- (`knowledge/vocab.rs`) and an unknown value is an invisible row (`0143_knowledge.sql:11-16`).
-- The new statuses `needs_review`, `verified_pending` and `anchored` need no migration for the same reason.

ALTER TABLE knowledge ADD COLUMN enforced_by TEXT;
ALTER TABLE knowledge ADD COLUMN approval TEXT;
