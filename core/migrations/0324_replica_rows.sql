-- Central and nodes, phase 1: the central's copy of what its nodes push. One row per (machine,
-- kind, source row); the JSON payload is the node's slim projection (`central::payload`), kept
-- verbatim. `source_seq` is the node's change counter for the row, so a late duplicate with an
-- older seq never replaces a newer state. `machine_id` is the authenticated node device's, never
-- the payload's.
--
-- The generated columns read what the unified views need straight from the payload, so the
-- central's totals are one SQL query over native and replicated rows alike.

CREATE TABLE replica_rows (
    machine_id  TEXT NOT NULL,
    kind        TEXT NOT NULL,
    source_id   TEXT NOT NULL,
    payload     TEXT NOT NULL,
    source_seq  INTEGER NOT NULL,
    received_at TEXT NOT NULL,
    project_id            INTEGER GENERATED ALWAYS AS (json_extract(payload, '$.project_id')) VIRTUAL,
    status                TEXT    GENERATED ALWAYS AS (json_extract(payload, '$.status')) VIRTUAL,
    cost_usd              REAL    GENERATED ALWAYS AS (json_extract(payload, '$.cost_usd')) VIRTUAL,
    created_at            TEXT    GENERATED ALWAYS AS (json_extract(payload, '$.created_at')) VIRTUAL,
    completed_at          TEXT    GENERATED ALWAYS AS (json_extract(payload, '$.completed_at')) VIRTUAL,
    mode                  TEXT    GENERATED ALWAYS AS (json_extract(payload, '$.mode')) VIRTUAL,
    session_id            TEXT    GENERATED ALWAYS AS (json_extract(payload, '$.session_id')) VIRTUAL,
    account_id            INTEGER GENERATED ALWAYS AS (json_extract(payload, '$.account_id')) VIRTUAL,
    imported_at           TEXT    GENERATED ALWAYS AS (json_extract(payload, '$.imported_at')) VIRTUAL,
    input_tokens          INTEGER GENERATED ALWAYS AS (json_extract(payload, '$.input_tokens')) VIRTUAL,
    cache_read_tokens     INTEGER GENERATED ALWAYS AS (json_extract(payload, '$.cache_read_tokens')) VIRTUAL,
    cache_creation_tokens INTEGER GENERATED ALWAYS AS (json_extract(payload, '$.cache_creation_tokens')) VIRTUAL,
    output_tokens         INTEGER GENERATED ALWAYS AS (json_extract(payload, '$.output_tokens')) VIRTUAL,
    gate_status           TEXT    GENERATED ALWAYS AS (json_extract(payload, '$.gate_status')) VIRTUAL,
    model_watch           TEXT    GENERATED ALWAYS AS (json_extract(payload, '$.model_watch')) VIRTUAL,
    model_requested_at    TEXT    GENERATED ALWAYS AS (json_extract(payload, '$.model_requested_at')) VIRTUAL,
    PRIMARY KEY (machine_id, kind, source_id)
);

-- The central's own runs and every node's, one shape. A native run's source id is its run id.
CREATE VIEW unified_runs AS
SELECT machine_id, CAST(id AS TEXT) AS source_id, project_id, status, cost_usd, created_at,
       completed_at, mode, session_id, account_id, imported_at, input_tokens, cache_read_tokens,
       cache_creation_tokens, output_tokens, gate_status, model_watch, model_requested_at
FROM runs
UNION ALL
SELECT machine_id, source_id, project_id, status, cost_usd, created_at, completed_at, mode,
       session_id, account_id, imported_at, input_tokens, cache_read_tokens,
       cache_creation_tokens, output_tokens, gate_status, model_watch, model_requested_at
FROM replica_rows WHERE kind = 'runs';
