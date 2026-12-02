-- Tickets-despacho (spec 2026-11-21, S13): data only, no new columns. Closing a ticket uses
-- `task_claims.close_note` and the event, never `closed_reason`/`fixed_by`. What needs git is done by a
-- startup step (`resolver::legacy_cleanup`), not here. Safe to run twice.
-- 1. The report counter is capped at 100; parked tickets stay parked (`parked_at` is not touched).
UPDATE task_claims SET report_count = MIN(report_count, 100) WHERE report_count > 100;
-- 2. A pending offer's TTL window starts at the migration. Same text format as `wave::stamp`
--    (fixed-width UTC, microseconds, `Z`), because the sweep compares it as TEXT.
UPDATE task_claims
   SET offered_at = strftime('%Y-%m-%dT%H:%M:%f', 'now') || '000Z'
 WHERE status = 'open' AND offered_to IS NOT NULL;
