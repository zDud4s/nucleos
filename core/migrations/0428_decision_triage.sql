-- Decision triage: the class a triage run gave a decision (noise | technical | owner, or
-- 'unclassified' when the run failed or was off; NULL while it is pending) and the same class and
-- proposal carried on the events of the decision log. See core/src/tree_job/decision_triage.rs.
ALTER TABLE decisions ADD COLUMN triage_class TEXT;
ALTER TABLE decision_events ADD COLUMN triage_class TEXT;
ALTER TABLE decision_events ADD COLUMN proposed_answer TEXT;
-- decisions.proposed_answer and decisions.triage_run_id already exist (migration 0376).
