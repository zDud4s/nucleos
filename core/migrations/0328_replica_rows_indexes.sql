-- Central and nodes, phase 1 fix: index the columns the analytics reads filter on.
--
-- The only index of `replica_rows` was its primary key (machine_id, kind, source_id), so a query by
-- `kind` (the second key column) scanned the whole table on every analytics request. `completed_at`
-- is a virtual generated column, which SQLite can index.
CREATE INDEX replica_rows_kind_completed ON replica_rows (kind, completed_at);
CREATE INDEX replica_rows_kind_machine ON replica_rows (kind, machine_id);
