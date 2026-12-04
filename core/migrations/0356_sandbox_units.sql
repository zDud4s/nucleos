-- Which pool account a sandbox unit runs as (spec 2026-09-14 D8.1). A unit keeps its account for
-- its whole life: `unit_id` is the primary key and `account` is unique, so one account serves one
-- unit at a time. `state` is a closed vocabulary validated in Rust and by the CHECK: bound
-- (in use) or quarantined (withheld from reuse until the owner clears it). The row is deleted when
-- the unit is removed, which frees the account.
CREATE TABLE sandbox_units (
    unit_id TEXT PRIMARY KEY,
    account TEXT NOT NULL UNIQUE,
    state TEXT NOT NULL DEFAULT 'bound' CHECK (state IN ('bound', 'quarantined')),
    bound_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
