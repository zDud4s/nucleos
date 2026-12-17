-- Structured Waiting payload of a decision (waiting-rework §S4.4): the JSON of the `WaitingPayload`
-- fields that derive from no other table (type, cause, impact, evidence, choices, answerable,
-- links, summary). NULL = a free-text producer; the reader then recognises a template or falls
-- back. Only the decision writers set it; `park` rewrites it when it reopens a used decision.
ALTER TABLE decisions ADD COLUMN payload TEXT;
