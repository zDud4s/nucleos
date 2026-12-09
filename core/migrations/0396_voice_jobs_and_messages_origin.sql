-- Where a job and a mid-run message came from, for the voice supervisor (voice-supervisor phase 2
-- spec, section 5: every run, job or message the supervisor creates records `origin = voice`).
--
-- 0119 gave `runs` an `origin`, and `POST /runs` writes it from `x-nucleos-origin: voice`. Two gaps
-- were left, both said out loud where they lived:
--
-- `jobs.origin`: `POST /jobs` only inserts the job; its runs are created later by the job tick, so a
-- header on the request had nothing to land on and every job run stayed NULL. The job now carries
-- the label from `POST /jobs` on, and the triggers below copy it onto each run it provisions. NULL, as in
-- 0119 and for the same reason: an origin is stated, never invented, and rows that predate the
-- column keep saying "nobody recorded this".
--
-- `run_message_origins`: `POST /runs/{id}/message` had no per-message column and only logged a voice
-- message. One row per accepted message that stated an origin: the run it went to, the origin, and
-- when. No text: the run's own session already holds what was said, and a second copy would be a
-- second place to forget to redact.

ALTER TABLE jobs ADD COLUMN origin TEXT;

-- The job's label onto its runs. Triggers, not code in the tick: a job run gets its `job_id` from an
-- UPDATE after the INSERT (`runs/create.rs`), and `POST /jobs` writes `jobs.origin` after `job::start`
-- returns, by which time the tick may already have provisioned the first node. Two triggers close
-- both orders: a run linked to a labelled job takes the label; a job labelled after its runs exist
-- hands it to them. Both only fill a NULL, so a run that stated its own origin keeps it.
CREATE TRIGGER runs_take_job_origin_on_insert AFTER INSERT ON runs
WHEN NEW.job_id IS NOT NULL AND NEW.origin IS NULL BEGIN
    UPDATE runs SET origin = (SELECT origin FROM jobs WHERE id = NEW.job_id)
    WHERE id = NEW.id AND origin IS NULL;
END;

CREATE TRIGGER runs_take_job_origin_on_link AFTER UPDATE OF job_id ON runs
WHEN NEW.job_id IS NOT NULL AND NEW.origin IS NULL BEGIN
    UPDATE runs SET origin = (SELECT origin FROM jobs WHERE id = NEW.job_id)
    WHERE id = NEW.id AND origin IS NULL;
END;

CREATE TRIGGER jobs_origin_follows_to_runs AFTER UPDATE OF origin ON jobs
WHEN NEW.origin IS NOT NULL BEGIN
    UPDATE runs SET origin = NEW.origin WHERE job_id = NEW.id AND origin IS NULL;
END;

CREATE TABLE run_message_origins (
    id         INTEGER PRIMARY KEY AUTOINCREMENT,
    run_id     INTEGER NOT NULL,
    origin     TEXT    NOT NULL,
    created_at TEXT    NOT NULL
);

CREATE INDEX run_message_origins_by_run ON run_message_origins (run_id);
