-- Done markers of the background data backfills (`backfill` in nucleos-core).
--
-- Migrations carry DDL only: a data backfill is registered with `backfill::register` and run in
-- bounded batches by a background task after startup, which writes its row here when the backfill
-- reports nothing left to do. A name present here is never run again. No data is touched.
CREATE TABLE backfills (
    name TEXT PRIMARY KEY,
    done_at TEXT NOT NULL,
    batches INTEGER NOT NULL DEFAULT 0,
    rows_done INTEGER NOT NULL DEFAULT 0
);
