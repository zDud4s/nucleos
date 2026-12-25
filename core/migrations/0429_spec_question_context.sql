-- Context of a spec question, supplied by the extractor: what the spec says and what is left to
-- decide, the options (a JSON list of {label, consequence}), the `##` section it was read from
-- (set by code, not by the model) and why only the owner can decide. NULL on every older row.
ALTER TABLE spec_questions ADD COLUMN context TEXT;
ALTER TABLE spec_questions ADD COLUMN options TEXT;
ALTER TABLE spec_questions ADD COLUMN section TEXT;
ALTER TABLE spec_questions ADD COLUMN why_owner TEXT;
