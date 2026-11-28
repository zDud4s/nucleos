-- The owner's single list of decisions, now that both sources exist. 0264 could only view
-- `spec_questions`; `decisions` (0263, widened by 0301 and 0310) is here, so the view is the union of
-- the two with one shape. It is replaced rather than 0264 edited, so databases that applied 0264
-- keep their checksum. `tree_id` and `node_id` are NULL for a spec question; `subject` is the spec
-- id for a spec question and the tree id (or empty) for a tree decision.
DROP VIEW IF EXISTS owner_decisions;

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
    NULL AS tree_id,
    NULL AS node_id
FROM spec_questions
UNION ALL
SELECT
    'tree_decision' AS origin,
    id AS id,
    COALESCE(tree_id, '') AS subject,
    question AS question,
    answer AS answer,
    status AS status,
    at AS created_at,
    answered_at AS answered_at,
    tree_id AS tree_id,
    node_id AS node_id
FROM decisions;
