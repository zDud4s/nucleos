-- One append-only log of state changes across entities (diagramas vivos, spec §4.1). `seq` is
-- AUTOINCREMENT so it never reuses a number after a prune: a reader that holds `seq = n` can ask
-- for "everything after n" and miss nothing. `from_state` is NULL for the row's first state.
-- DDL only.
CREATE TABLE state_transitions (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    at          TEXT    NOT NULL,
    entity_kind TEXT    NOT NULL,
    entity_id   TEXT    NOT NULL,
    from_state  TEXT,
    to_state    TEXT    NOT NULL,
    cause       TEXT    NOT NULL,
    run_id      INTEGER
);
CREATE INDEX state_transitions_entity ON state_transitions (entity_kind, entity_id, seq);
