-- Decision triage (D1a): rules close what the owner would only dismiss, each with a recorded reason,
-- never by deletion, and every close is revertible (`reopen`).
--
-- `closed_reason` is a closed vocabulary validated in Rust (`spec_backlog::triage_rules::Reason`),
-- `closed_by` is `rule:<name>` or `owner`, `closed_at` is RFC 3339 text. `duplicate_of` points at the
-- row that survives a dedup. `citation` and `proposed_answer` hold a triage proposal for the owner
-- (a row in the hidden `triage` status is excluded from the default list); `triage_run_id` names the
-- run that wrote it. `reopened_*` record the last revert. `cause` is the structured cause (JSON) an
-- emitter passes so rules never match free text, and `tree_id` is filled from it for stale parks.
ALTER TABLE spec_questions ADD COLUMN closed_reason TEXT;
ALTER TABLE spec_questions ADD COLUMN closed_by TEXT;
ALTER TABLE spec_questions ADD COLUMN closed_at TEXT;
ALTER TABLE spec_questions ADD COLUMN duplicate_of TEXT;
ALTER TABLE spec_questions ADD COLUMN citation TEXT;
ALTER TABLE spec_questions ADD COLUMN proposed_answer TEXT;
ALTER TABLE spec_questions ADD COLUMN triage_run_id TEXT;
ALTER TABLE spec_questions ADD COLUMN reopened_at TEXT;
ALTER TABLE spec_questions ADD COLUMN reopened_by TEXT;

ALTER TABLE decisions ADD COLUMN closed_reason TEXT;
ALTER TABLE decisions ADD COLUMN closed_by TEXT;
ALTER TABLE decisions ADD COLUMN closed_at TEXT;
ALTER TABLE decisions ADD COLUMN duplicate_of TEXT;
ALTER TABLE decisions ADD COLUMN citation TEXT;
ALTER TABLE decisions ADD COLUMN proposed_answer TEXT;
ALTER TABLE decisions ADD COLUMN triage_run_id TEXT;
ALTER TABLE decisions ADD COLUMN reopened_at TEXT;
ALTER TABLE decisions ADD COLUMN reopened_by TEXT;
ALTER TABLE decisions ADD COLUMN cause TEXT;

CREATE INDEX spec_questions_closed_reason ON spec_questions (closed_reason);
CREATE INDEX decisions_closed_reason ON decisions (closed_reason);

DROP VIEW owner_decisions;
CREATE VIEW owner_decisions AS
SELECT
    'spec_question' AS origin,
    id AS id,
    spec_id AS subject,
    question AS question,
    answer AS answer,
    status AS status,
    created_at AS created_at,
    answered_at AS answered_at,
    closed_reason AS closed_reason,
    closed_by AS closed_by,
    closed_at AS closed_at,
    duplicate_of AS duplicate_of,
    citation AS citation,
    proposed_answer AS proposed_answer,
    triage_run_id AS triage_run_id,
    reopened_at AS reopened_at,
    reopened_by AS reopened_by
FROM spec_questions;
