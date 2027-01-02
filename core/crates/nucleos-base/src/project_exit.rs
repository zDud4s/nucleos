//! How a project leaves the núcleo, and what it leaves behind.
//!
//! Removing a project and deleting its folder are two separate acts. Removal takes the project off
//! the roster, touches nothing on disk and is undone by adding the folder again; deleting the folder
//! is irreversible, so it has its own route rather than a flag on the first.
//!
//! History is kept unless the owner says otherwise at the moment of removal, so `record` counts what
//! is actually there first and the shell shows it beside the "forget the history" checkbox.

use serde::Serialize;
use sqlx::SqlitePool;
use std::path::{Path, PathBuf};

/// The observations of one project's chats, by the exact shape `<project>:chat:<digits>`. Never
/// `LIKE`: a project id may hold `_`, `%` or `:` (ids are not validated on creation).
/// `a:chat:5:chat:9` belongs to the project `a:chat:5`, not to `a`: its tail `5:chat:9` is not
/// digits. `-:chat:N` (no project) and `week:...` have no project and fall to the 60-day sweep.
const CHAT_OBSERVATIONS: &str = "SELECT id FROM knowledge
     WHERE scope_kind = 'observation'
       AND substr(scope_id, 1, length(?1) + 6) = ?1 || ':chat:'
       AND length(scope_id) > length(?1) + 6
       AND substr(scope_id, length(?1) + 7) NOT GLOB '*[^0-9]*'";

/// Every table in this database that carries a `project_id`, minus `autopilot_state` itself.
///
/// Written out on purpose, not derived from `sqlite_master`: a schema change must not silently widen
/// what "forget the history" deletes. `every_project_scoped_table_is_listed` reads the live schema
/// and fails when a migration adds a table, so a person decides whether it is project history.
///
/// `autopilot_state` is absent because it is the roster row, which goes whether or not the history
/// does.
const PROJECT_SCOPED: &[&str] = &[
    "attention_heartbeats",
    "automation_firings",
    // The project's branch-gc dry-run marker (migration 0401).
    "branch_gc_dry_runs",
    "browser_profiles",
    "browser_sessions",
    "browser_sites",
    "browser_writes",
    // A forgotten project's open questions must hold nothing, nor be answered later.
    "capture_requests",
    // `capture_digests` has no `project_id`: it is not here on purpose; `remove` deletes it
    // through `json_each(job_ids)`.
    "ci_watch",
    "context_entries",
    "context_file_state",
    "context_files",
    "context_quarantine",
    // Dev time goes with the project. Its file offsets in `devtime_files` are deliberately KEPT:
    // re-adding the folder then counts time from that moment on, instead of resurrecting old time
    // from transcripts that still exist on disk.
    "devtime_cwd_map",
    "devtime_findings",
    // The parent of six session-keyed tables; those are written out in `remove`, ahead of the loop.
    "devtime_sessions",
    // `devtime_action_state` has no `project_id`: the on/shadow/live state is per (action, rule) for
    // the whole machine, and it stays.
    "devtime_shadow",
    "devtime_turn_stats",
    // A forgotten project must not be distilled later.
    "distill_queue",
    "feed",
    "fleet_exclusions",
    "jobs",
    // The guard that makes a lineage's correction happen once: a stale guard in a re-added project
    // would only point at runs that no longer exist.
    "judge_corrections",
    "map_decisions",
    "map_layer_imports",
    "map_layer_modules",
    "map_layer_overrides",
    // A re-added folder must start with no gate verdict inherited from a repository no longer on record.
    "postgate_state",
    // No foreign key, so a plain removal keeps a project's health history; forgetting takes it.
    "postgate_transitions",
    "project_commands",
    "project_descriptors",
    // A row here is a standing grant to push or merge for an autonomous run without asking. Forgetting
    // a project and re-adding the folder must not hand its runs that authority again.
    "project_git_ops",
    "project_github_ops",
    // Same resurrection argument: a forgotten judge choice must not come back on re-adding.
    "project_judge",
    "project_land_targets",
    // A forgotten project's pause must not hold a re-added folder's runs.
    "project_pauses",
    "project_shell_rules",
    "project_slots",
    "proposals",
    "repo_trigger_state",
    // The resource manager's audit of reclaim decisions taken for the project: its history.
    "resource_actions",
    "run_presets",
    "runs",
    "scheduler_state",
    // Pending and past wake-ups owed to the sessions that launched the project's trees (migration
    // 0353): the project's working history, so forgetting the project takes them and no session is
    // woken for it later. Rows of a tree with no project carry `project_id` '' and never match a
    // project id, so they stay.
    "session_wakes",
    "shadow_decision_days",
    // Readiness summary derived from the two rollups around it (migration 0405).
    "shadow_readiness_summary",
    "shadow_reviewed_actions",
    // What this machine shared from the project, or received for it. Kept after the lessons are gone,
    // it would withdraw them from every other machine.
    "shared_lessons",
    // The house's rows (`project_id` NULL raw, '' daily) never match a project id, so they stay.
    "slot_samples",
    "slot_samples_daily",
    "spec_finish_intents",
    "spec_finish_spec_intents",
    // Only the registry row goes: the files on disk are not touched. Specs with no project never
    // match. `spec_criteria`, `spec_deps` and `spec_questions` have no `project_id` and no foreign
    // key, so neither this list nor VIA_PARENT reaches them: they are written out in `remove`,
    // ahead of the loop.
    "specs",
    "target_watch",
    // Their event log hangs off task_claims (VIA_PARENT below).
    "task_claims",
    // The project's task metrics (migration 0386): per-project history. The owner's interventions
    // hang off them and are deleted in `remove`, ahead of the loop.
    "task_metrics",
    "task_sessions",
    // Jobs with no project never match. `tree_transitions` and `tree_budgets` have no `project_id`
    // and no foreign key, so neither this list nor VIA_PARENT reaches them: they are written out
    // in `remove`, ahead of the loop.
    "tree_jobs",
    "tree_launches",
    "vcs_requests",
    "verification_observations",
    "verify_cache",
    "verify_requests",
    "verify_runs",
    "webhook_deliveries",
    // Roots opened with no project never match, so they stay.
    "work_nodes",
    "workflow_param_history",
    "workflow_records",
    "worktree_touched_paths",
    "worktrees",
    // Ledger rows of the project's write sites. Only the rows go, never the directories; a re-added
    // folder registers its sites again. Rows with no project (`project_id` NULL) never match.
    "write_sites",
];

/// The tables that belong to a project through a parent rather than by carrying its name.
///
/// `(child, its column, the project-scoped parent)`, joined on the parent's `id`.
///
/// Tables like `map_stamps` and `map_triage` have no `project_id` on purpose (a decision already
/// belongs to one project), so every read and delete goes through `map_decisions`. With
/// `foreign_keys` off (it is on, see `storage.rs`) a forget would orphan them silently; on, a missed
/// entry is a refused DELETE.
const VIA_PARENT: &[(&str, &str, &str)] = &[
    ("job_nodes", "job_id", "jobs"),
    ("job_notes", "job_id", "jobs"),
    ("map_anchors", "decision_id", "map_decisions"),
    ("map_stamps", "decision_id", "map_decisions"),
    ("map_triage", "decision_id", "map_decisions"),
    // A run's briefing trail, owned through its run. Its sibling `knowledge_events` is NOT here and
    // could not be: this list joins on the `id` of a project-scoped parent, and `knowledge` is not
    // (its scope is two columns). See the statements written out in `remove`.
    ("run_knowledge", "run_id", "runs"),
    // The CASCADE would take it anyway; listing it keeps the forget explicit.
    ("run_loadout", "run_id", "runs"),
    // A spec's stored scope ticket (migration 20261222020000), owned through its spec. The CASCADE
    // would take it too; listing it keeps the forget explicit.
    ("spec_scope_tickets", "spec_id", "specs"),
    // The owner's path approvals on a ticket (migration 0383). The CASCADE would take them too.
    ("task_approved_merges", "task_id", "task_claims"),
    ("task_approved_paths", "task_id", "task_claims"),
    // A task claim's event log, owned through its task.
    ("task_claim_events", "task_id", "task_claims"),
    ("task_claim_reports", "task_id", "task_claims"),
    // The trees a ticket is bound to (migration 20261226120000). The CASCADE would take them too.
    ("task_claim_trees", "task_id", "task_claims"),
    // The append-only facts journal of a tree job (migration 0356): owned by the project through its
    // tree job only, like the claim logs above.
    ("tree_journal", "tree_job_id", "tree_jobs"),
];

/// What a project has on record, in the nouns somebody would recognise.
///
/// Not every table the forget clears: bookkeeping with no screen (`scheduler_state`,
/// `repo_trigger_state`) is left out. These seven are the ones the app surfaces.
#[derive(Debug, Default, Serialize, sqlx::FromRow)]
pub struct Forgets {
    pub runs: i64,
    pub jobs: i64,
    pub proposals: i64,
    pub decisions: i64,
    pub stamps: i64,
    pub commands: i64,
    pub feed: i64,
}

/// What is still going on in this project right now.
///
/// Kept apart from `Forgets`: that is what a removal would erase, this is what makes it refuse.
#[derive(Debug, Default, Serialize, sqlx::FromRow)]
pub struct Holds {
    /// Slots taken right now — a run, a job or one of a job's items, working here.
    pub slots: i64,
    /// Worktrees still checked out on the disk: a row in `worktrees` with no `removed_at`.
    ///
    /// Counted apart from slots: a worktree can outlive its work, and removing the project would
    /// strand a directory nothing in the app can find again.
    pub worktrees: i64,
}

/// What a project would lose, and what is holding it.
#[derive(Debug, Default, Serialize)]
pub struct ProjectRecord {
    pub forgets: Forgets,
    pub holds: Holds,
}

/// What happened when a removal was asked for.
#[derive(Debug)]
pub enum Removed {
    /// The roster row is gone. `forgotten` is how many history rows went with it — zero when the
    /// history was kept, which is the default.
    Done { forgotten: u64 },
    /// Nothing on the roster answers to that name.
    NotRegistered,
    /// Work is still in flight here. Nothing was touched.
    Held(Holds),
    /// Something outside this project's history still points into it, so forgetting it would leave
    /// a dangling reference. Nothing was touched, and removing without forgetting still works.
    Referenced,
}

/// One read of everything a removal would touch, or `None` for a project nobody registered.
///
/// The roster row is checked first, not inferred from the counts: an empty project and a missing one
/// both count zero. Scalar subqueries keep it to one statement instead of seven round trips.
pub async fn record(pool: &SqlitePool, project_id: &str) -> sqlx::Result<Option<ProjectRecord>> {
    let registered: bool =
        sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM autopilot_state WHERE project_id = ?)")
            .bind(project_id)
            .fetch_one(pool)
            .await?;
    if !registered {
        return Ok(None);
    }

    let forgets: Forgets = sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM runs             WHERE project_id = ?1) AS runs,
                (SELECT COUNT(*) FROM jobs             WHERE project_id = ?1) AS jobs,
                (SELECT COUNT(*) FROM proposals        WHERE project_id = ?1) AS proposals,
                (SELECT COUNT(*) FROM map_decisions    WHERE project_id = ?1) AS decisions,
                -- Through the decision, because `map_stamps` deliberately carries no `project_id`
                -- of its own — 0124's column comment argues for exactly that, and names this join
                -- as the price. A count that skipped it would be a count of every owner's stamps.
                (SELECT COUNT(*) FROM map_stamps
                   JOIN map_decisions ON map_decisions.id = map_stamps.decision_id
                  WHERE map_decisions.project_id = ?1)                        AS stamps,
                (SELECT COUNT(*) FROM project_commands WHERE project_id = ?1) AS commands,
                (SELECT COUNT(*) FROM feed             WHERE project_id = ?1) AS feed",
    )
    .bind(project_id)
    .fetch_one(pool)
    .await?;

    Ok(Some(ProjectRecord {
        forgets,
        holds: holds(pool, project_id).await?,
    }))
}

/// The two counts that decide whether a removal is allowed at all.
///
/// Its own function because `remove` runs it again inside the write transaction.
async fn holds<'e, E>(executor: E, project_id: &str) -> sqlx::Result<Holds>
where
    E: sqlx::Executor<'e, Database = sqlx::Sqlite>,
{
    sqlx::query_as(
        "SELECT (SELECT COUNT(*) FROM project_slots WHERE project_id = ?1) AS slots,
                (SELECT COUNT(*) FROM worktrees
                  WHERE project_id = ?1 AND removed_at IS NULL)            AS worktrees",
    )
    .bind(project_id)
    .fetch_one(executor)
    .await
}

/// Take a project off the roster, optionally forgetting everything it did.
///
/// **The delete happens before the check, and that ordering is the guard.** SQLite takes the write
/// lock on the first writing statement, so deleting the roster row first stops a run claiming a slot
/// between "nothing is in flight" and "the project is gone". If held, the transaction rolls back.
///
/// `defer_foreign_keys` makes the forget expressible: the project's history references itself in
/// both directions (a run naming its successor, a job naming its item runs), so no immediate-delete
/// order succeeds. The checks run at `COMMIT`; the one failure left is something OUTSIDE the
/// project's history pointing into it, and the commit then refuses.
pub async fn remove(
    pool: &SqlitePool,
    project_id: &str,
    forget_history: bool,
) -> sqlx::Result<Removed> {
    let mut tx = pool.begin().await?;
    sqlx::query("PRAGMA defer_foreign_keys = ON")
        .execute(&mut *tx)
        .await?;

    let gone = sqlx::query("DELETE FROM autopilot_state WHERE project_id = ?")
        .bind(project_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
    if gone == 0 {
        tx.rollback().await?;
        return Ok(Removed::NotRegistered);
    }

    let holding = holds(&mut *tx, project_id).await?;
    if holding.slots > 0 || holding.worktrees > 0 {
        tx.rollback().await?;
        return Ok(Removed::Held(holding));
    }

    let mut forgotten = 0;
    if forget_history {
        // Table names are interpolated and every value is bound: a table name cannot be a SQLite
        // parameter. `AssertSqlSafe` is justified because every name comes from the two consts at
        // the top of this file and the one caller-supplied value is the bound `?`.
        //
        // Two shapes neither list can express: the knowledge scope is two columns, and a job-scoped
        // row names its job in a polymorphic TEXT column with no foreign key. Written out here
        // rather than bent into a list.
        //
        // **BEFORE the two loops, and that position is load-bearing.** `defer_foreign_keys` does
        // nothing for a statement that READS a table another statement deletes: `jobs` is in
        // `PROJECT_SCOPED`, so run after that loop these find no jobs and silently leave every
        // job-scoped row behind. `knowledge_events` goes before `knowledge`, and
        // `knowledge_embeddings` before both (it reads `knowledge` to find its rows), for the same reason.
        //
        // The CAST is required: `jobs.id` is INTEGER and `scope_id` is TEXT, so comparing without it
        // matches NOTHING.
        //
        // The general lessons whose `knowledge` evidence is ALL this project's rows, chosen into a
        // temp table BEFORE the statements below delete the rows this one reads. `note` references
        // have no project and do not make the evidence mixed. Ids compare by equality, never LIKE;
        // the observation arm is `<project>:chat:<n>` by `substr`, since a project id may hold a
        // LIKE wildcard.
        sqlx::query("CREATE TEMP TABLE forgotten_lessons (id INTEGER PRIMARY KEY)")
            .execute(&mut *tx)
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO forgotten_lessons (id)
             SELECT g.id FROM knowledge g
              WHERE g.distill_cause = 'generalised' AND json_valid(g.evidence)
                AND EXISTS (SELECT 1 FROM json_each(g.evidence) e
                             WHERE json_extract(e.value, '$.t') = 'knowledge')
                AND NOT EXISTS (SELECT 1 FROM json_each(g.evidence) e
                     WHERE json_extract(e.value, '$.t') = 'knowledge'
                       AND COALESCE(json_extract(e.value, '$.id'), -1) NOT IN (
                           SELECT id FROM knowledge
                            WHERE (scope_kind = 'project' AND scope_id = ?1)
                               OR (scope_kind = 'job'
                                   AND scope_id IN (SELECT CAST(id AS TEXT) FROM jobs WHERE project_id = ?1))
                               OR id IN ({CHAT_OBSERVATIONS})))"
        )))
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
        // The themes read the knowledge rows the statements below delete, so they run first. A theme
        // that loses a knowledge member keeps living with a NULL centroid (recomputed next run) and
        // without the synthesis built on that member; a `proposed` theme left with fewer than 3
        // members is deleted. Notes have no project and keep counting as live members. The chat
        // observations and `forgotten_lessons` count too: `themes::candidates` takes `observed` and
        // `distiller` rows as members.
        let gone = format!(
            "SELECT id FROM knowledge
              WHERE (scope_kind = 'project' AND scope_id = ?1)
                 OR (scope_kind = 'job'
                     AND scope_id IN (SELECT CAST(id AS TEXT) FROM jobs WHERE project_id = ?1))
                 OR id IN ({CHAT_OBSERVATIONS})
                 OR id IN (SELECT id FROM forgotten_lessons)"
        );
        sqlx::query("CREATE TEMP TABLE _theme_affected (id INTEGER PRIMARY KEY)")
            .execute(&mut *tx)
            .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO _theme_affected (id)
             SELECT DISTINCT theme_id FROM theme_members
              WHERE member_kind = 'knowledge' AND member_id IN ({gone})"
        )))
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM theme_members
              WHERE member_kind = 'knowledge' AND member_id IN ({gone})"
        )))
        .bind(project_id)
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "UPDATE themes
                SET centroid = NULL, synthesis = NULL, synthesis_basis = NULL,
                    synthesis_at = NULL, synthesis_model = NULL
              WHERE id IN (SELECT id FROM _theme_affected)",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query(
            "CREATE TEMP TABLE _theme_thin AS
             SELECT id FROM themes
              WHERE state = 'proposed' AND id IN (SELECT id FROM _theme_affected)
                AND (SELECT COUNT(*) FROM theme_members m
                      WHERE m.theme_id = themes.id AND m.excluded = 0) < 3",
        )
        .execute(&mut *tx)
        .await?;
        sqlx::query("DELETE FROM theme_members WHERE theme_id IN (SELECT id FROM _theme_thin)")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DELETE FROM themes WHERE id IN (SELECT id FROM _theme_thin)")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DROP TABLE _theme_thin")
            .execute(&mut *tx)
            .await?;
        sqlx::query("DROP TABLE _theme_affected")
            .execute(&mut *tx)
            .await?;
        for sql in [
            "DELETE FROM knowledge_embeddings WHERE knowledge_id IN (SELECT id FROM forgotten_lessons)",
            "DELETE FROM knowledge_embed_failures WHERE knowledge_id IN (SELECT id FROM forgotten_lessons)",
            "DELETE FROM knowledge_events WHERE knowledge_id IN (SELECT id FROM forgotten_lessons)",
            "DELETE FROM knowledge WHERE id IN (SELECT id FROM forgotten_lessons)",
        ] {
            forgotten += sqlx::query(sql).execute(&mut *tx).await?.rows_affected();
        }
        sqlx::query("DROP TABLE forgotten_lessons")
            .execute(&mut *tx)
            .await?;

        // `machine` appears in none of the statements on purpose: machine rows are not a project's.
        forgotten += sqlx::query(
            "DELETE FROM knowledge_embeddings
              WHERE knowledge_id IN (
                    SELECT id FROM knowledge
                     WHERE (scope_kind = 'project' AND scope_id = ?1)
                        OR (scope_kind = 'job'
                            AND scope_id IN (SELECT CAST(id AS TEXT) FROM jobs WHERE project_id = ?1)))",
        )
        .bind(project_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        // A forgotten row's id must not stay marked as a failure when the id is reused.
        forgotten += sqlx::query(
            "DELETE FROM knowledge_embed_failures
              WHERE knowledge_id IN (
                    SELECT id FROM knowledge
                     WHERE (scope_kind = 'project' AND scope_id = ?1)
                        OR (scope_kind = 'job'
                            AND scope_id IN (SELECT CAST(id AS TEXT) FROM jobs WHERE project_id = ?1)))",
        )
        .bind(project_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        forgotten += sqlx::query(
            "DELETE FROM knowledge_events
              WHERE knowledge_id IN (
                    SELECT id FROM knowledge
                     WHERE (scope_kind = 'project' AND scope_id = ?1)
                        OR (scope_kind = 'job'
                            AND scope_id IN (SELECT CAST(id AS TEXT) FROM jobs WHERE project_id = ?1)))",
        )
        .bind(project_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        forgotten += sqlx::query(
            "DELETE FROM knowledge
              WHERE (scope_kind = 'project' AND scope_id = ?1)
                 OR (scope_kind = 'job'
                     AND scope_id IN (SELECT CAST(id AS TEXT) FROM jobs WHERE project_id = ?1))",
        )
        .bind(project_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        // The project's chat observations: children first, rows last, before the loops.
        for table in [
            "knowledge_embeddings",
            "knowledge_embed_failures",
            "knowledge_events",
        ] {
            // SAFETY: interpolates a literal table name and the `CHAT_OBSERVATIONS` const only; the
            // project id is bound.
            forgotten += sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE knowledge_id IN ({CHAT_OBSERVATIONS})"
            )))
            .bind(project_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        forgotten += sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM knowledge WHERE id IN ({CHAT_OBSERVATIONS})"
        )))
        .bind(project_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        // The devtime children hang off `devtime_sessions` by `session_id` (TEXT, no foreign key, and
        // not `id`), which `VIA_PARENT` cannot express. BEFORE the `PROJECT_SCOPED` loop, which
        // deletes `devtime_sessions`. `devtime_files` and `devtime_ingest_status` are deliberately
        // not touched: the offsets stop a re-added folder from being re-ingested from the start.
        for child in [
            "devtime_turns",
            "devtime_messages",
            "devtime_attempts",
            "devtime_spans",
            "devtime_markers",
            "devtime_attempt_marks",
        ] {
            forgotten += sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {child}
                  WHERE session_id IN (SELECT session_id FROM devtime_sessions WHERE project_id = ?)"
            )))
            .bind(project_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }

        // Owner feedback survives every recompute but is still this project's dev time. A mark names
        // its session when it has one; a cross-session mark is found through the finding it judged.
        // Before the loop, which deletes both `devtime_sessions` and `devtime_findings`.
        forgotten += sqlx::query(
            "DELETE FROM devtime_feedback
              WHERE session_id IN (SELECT session_id FROM devtime_sessions WHERE project_id = ?1)
                 OR finding_key IN (SELECT finding_key FROM devtime_findings WHERE project_id = ?1)",
        )
        .bind(project_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        // A digest names jobs of several projects (`job_ids` JSON) and has no `project_id`, so no
        // loop reaches it. BEFORE the `PROJECT_SCOPED` loop, which deletes `jobs`: this reads
        // them. The feed line goes first, because it is found through the digest row.
        let cited = "EXISTS (SELECT 1 FROM json_each(d.job_ids) je
                              JOIN jobs j ON j.id = je.value WHERE j.project_id = ?1)";
        forgotten += sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM feed WHERE subject IN
                 (SELECT 'capture_digest:' || d.id FROM capture_digests d WHERE {cited})"
        )))
        .bind(project_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        forgotten += sqlx::query(sqlx::AssertSqlSafe(format!(
            "DELETE FROM capture_digests WHERE id IN (SELECT d.id FROM capture_digests d WHERE {cited})"
        )))
        .bind(project_id)
        .execute(&mut *tx)
        .await?
        .rows_affected();

        // The spec registry's children and the tree tables name their parent in a TEXT column with no
        // foreign key, and `every_child_of_a_project_scoped_table_is_listed` holds `VIA_PARENT` to
        // exactly the tables that have one, so they are written out here. BEFORE the `PROJECT_SCOPED`
        // loop, which deletes the `specs`, `work_nodes` and `tree_jobs` these read.
        //
        // A dependency goes if either end does. A job's root or linked node may carry no
        // `project_id`, so the job reaches its transitions too. A budget is keyed on the root, so
        // only a root of this project takes it (`work_nodes` lets a child name its own project).
        for sql in [
            "DELETE FROM spec_criteria
              WHERE spec_id IN (SELECT id FROM specs WHERE project_id = ?1)",
            "DELETE FROM spec_questions
              WHERE spec_id IN (SELECT id FROM specs WHERE project_id = ?1)",
            "DELETE FROM spec_deps
              WHERE spec_id IN (SELECT id FROM specs WHERE project_id = ?1)
                 OR depends_on IN (SELECT id FROM specs WHERE project_id = ?1)",
            "DELETE FROM tree_transitions
              WHERE node_id IN (
                    SELECT id FROM work_nodes
                     WHERE project_id = ?1
                        OR tree_job_id IN (SELECT id FROM tree_jobs WHERE project_id = ?1)
                    UNION
                    SELECT root_node_id FROM tree_jobs WHERE project_id = ?1)",
            "DELETE FROM tree_budgets
              WHERE tree_id IN (
                    SELECT id FROM work_nodes WHERE project_id = ?1 AND id = root_id
                    UNION
                    SELECT root_node_id FROM tree_jobs WHERE project_id = ?1)",
            // The owner's interventions on a task (migration 0386): no foreign key, like the above.
            "DELETE FROM task_interventions
              WHERE task_id IN (SELECT id FROM task_metrics WHERE project_id = ?1)",
        ] {
            forgotten += sqlx::query(sql)
                .bind(project_id)
                .execute(&mut *tx)
                .await?
                .rows_affected();
        }

        // `settings` keys project documents by the text scope `project:<id>`, not a `project_id`
        // column, so neither the loop nor the schema-honesty test sees them. Their history goes too,
        // or a re-added project would inherit old version numbers. Machine documents stay. The
        // caller reloads the settings snapshot after this commits.
        for table in ["settings", "settings_history"] {
            forgotten += sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE scope = 'project:' || ?"
            )))
            .bind(project_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }

        // Children first, which keeps the statement log readable when one fails.
        for (child, key, parent) in VIA_PARENT {
            forgotten += sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {child}
                  WHERE {key} IN (SELECT id FROM {parent} WHERE project_id = ?)"
            )))
            .bind(project_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
        for table in PROJECT_SCOPED {
            forgotten += sqlx::query(sqlx::AssertSqlSafe(format!(
                "DELETE FROM {table} WHERE project_id = ?"
            )))
            .bind(project_id)
            .execute(&mut *tx)
            .await?
            .rows_affected();
        }
    }

    // Where every deferred check lands. A failure here means something outside this project's
    // history still points into it (e.g. a team that directed one of its runs); it gets its own
    // answer rather than a 500, since removing without forgetting still works.
    match tx.commit().await {
        Ok(()) => Ok(Removed::Done { forgotten }),
        Err(error) if is_foreign_key_violation(&error) => Ok(Removed::Referenced),
        Err(error) => Err(error),
    }
}

/// SQLite's `SQLITE_CONSTRAINT_FOREIGNKEY`, which is `787` and reaches us as a string.
///
/// Matched on the code, not the message: SQLite rewords its messages between releases.
fn is_foreign_key_violation(error: &sqlx::Error) -> bool {
    matches!(error, sqlx::Error::Database(db) if db.code().as_deref() == Some("787"))
}

/* ------------------------------------------------------------------ the folder -- */

/// Why a folder may not be deleted, in the words the screen will use.
///
/// Every one is checked before anything is touched, and every one names what to do instead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsafe {
    /// The project has no folder recorded, so there is nothing on a disk to delete.
    NoRoot,
    /// A drive root, a home directory, or a path one level below a root.
    TooBig(String),
    /// Another registered project lives inside this folder, and would go with it.
    HoldsAnother(String),
    /// Forgetting the history is what got refused, not the folder. Its own variant because the
    /// escape is the opposite of giving up: untick the box and the same button works.
    HistoryReferenced,
}

impl Unsafe {
    /// The sentence, built where the reason is known rather than in the shell.
    pub fn detail(&self) -> String {
        match self {
            Self::NoRoot => {
                "this project has no folder recorded, so there is nothing to delete".into()
            }
            Self::TooBig(path) => format!(
                "{path} is too near the top of a disk for this app to delete — \
                 delete it yourself if that is really what you want"
            ),
            Self::HoldsAnother(other) => format!(
                "{other} is registered inside this folder and would go with it — \
                 remove that project first, or delete the folder yourself"
            ),
            Self::HistoryReferenced => "something outside this project still points at its \
                 history — untick the box and the folder still goes"
                .into(),
        }
    }

    /// The stable name the shell switches on.
    pub fn code(&self) -> &'static str {
        match self {
            Self::NoRoot => "no_root",
            Self::TooBig(_) => "root_too_big",
            Self::HoldsAnother(_) => "holds_another_project",
            Self::HistoryReferenced => "history_referenced",
        }
    }
}

/// A path this app will not delete, whatever it is asked.
///
/// **Two normal components, minimum.** A drive root, `/`, and `C:\repos` are refused;
/// `C:\repos\alpha` is not. Deliberately blunt: wrongly refusing `D:\work` costs one sentence,
/// the opposite mistake costs a disk. A relative path is refused outright, since it would resolve
/// against the daemon's working directory.
fn too_big_to_delete(root: &Path) -> bool {
    // `dirs` is not a dependency here: these two variables are what every shell sets, and a
    // machine that sets neither falls through to the component rule rather than to a delete.
    let homes = ["USERPROFILE", "HOME"]
        .into_iter()
        .filter_map(|variable| std::env::var(variable).ok());
    too_big_beside(root, homes)
}

/// The rule itself, with the home directories handed in.
///
/// Split from the reader above so tests can pass homes in instead of mutating the process
/// environment, which is unsound under a multi-threaded runner.
fn too_big_beside(root: &Path, homes: impl IntoIterator<Item = String>) -> bool {
    use std::path::Component;

    if !root.is_absolute() {
        return true;
    }
    let normal = root
        .components()
        .filter(|part| matches!(part, Component::Normal(_)))
        .count();
    if normal < 2 || macos_system_folder(root) {
        return true;
    }
    // The home directory, and everything it is inside: `C:/Users` is the one that gets missed, and
    // it takes every account on the machine with it.
    for home in homes {
        let home = PathBuf::from(home);
        if home.as_os_str().is_empty() {
            continue;
        }
        if root == home || home.starts_with(root) {
            return true;
        }
    }
    false
}

/// PURE (no file system): the macOS folders two components deep that hold far more than a project.
///
/// Refused: a whole mounted disk (`/Volumes/<name>`), `/Users/Shared`, `/Applications` and anything
/// inside it (an installed app, never a project), and anything under `/System`. Matched on path
/// components and case-insensitively, as the default macOS volume is; a `/`-rooted path holding
/// `..` is refused too, since its depth says nothing. Applied on every OS: these
/// names only match a path rooted at `/` with no drive prefix, which Windows refuses as relative
/// already, and on Linux a refusal there costs one sentence, never a disk.
fn macos_system_folder(root: &Path) -> bool {
    use std::path::Component;

    let mut components = root.components();
    if components.next() != Some(Component::RootDir) {
        return false;
    }
    let mut names = Vec::new();
    for part in components {
        match part {
            Component::Normal(name) => names.push(name.to_str().unwrap_or_default()),
            // `..` makes the depth meaningless (`/Volumes/Disk/x/..` is the disk): refuse.
            _ => return true,
        }
    }
    let is = |index: usize, expected: &str| {
        names
            .get(index)
            .is_some_and(|name| name.eq_ignore_ascii_case(expected))
    };
    let depth = names.len();
    (is(0, "Volumes") && depth <= 2)
        || (is(0, "Users") && is(1, "Shared") && depth <= 2)
        || is(0, "Applications")
        || is(0, "System")
}

/// Whether this project's folder may be deleted, and why not when it may not.
///
/// Its own function because the screen asks it before drawing the control and the route asks it
/// again before acting.
pub async fn folder_check(
    pool: &SqlitePool,
    project_id: &str,
    root: Option<&str>,
) -> sqlx::Result<Result<PathBuf, Unsafe>> {
    let Some(root) = root.filter(|path| !path.trim().is_empty()) else {
        return Ok(Err(Unsafe::NoRoot));
    };
    let root = PathBuf::from(root);
    if too_big_to_delete(&root) {
        return Ok(Err(Unsafe::TooBig(root.to_string_lossy().into_owned())));
    }

    // A project registered inside this one (a monorepo beside one of its packages): deleting the
    // outer folder would leave the inner roster row pointing at nothing.
    let others: Vec<(String, Option<String>)> = sqlx::query_as(
        "SELECT project_id, project_root FROM autopilot_state WHERE project_id != ?",
    )
    .bind(project_id)
    .fetch_all(pool)
    .await?;
    for (other_id, other_root) in others {
        let Some(other_root) = other_root else {
            continue;
        };
        if Path::new(&other_root).starts_with(&root) {
            return Ok(Err(Unsafe::HoldsAnother(other_id)));
        }
    }

    Ok(Ok(root))
}

/// What happened when a folder deletion was asked for.
#[derive(Debug)]
pub enum Deleted {
    /// The folder is gone and the project is off the roster.
    Done { forgotten: u64 },
    /// Nothing on the roster answers to that name.
    NotRegistered,
    /// Work is still in flight here. Nothing was touched.
    Held(Holds),
    /// The folder is one this app will not delete.
    Refused(Unsafe),
    /// The roster row went and the folder did not, wholly or in part. The one outcome that leaves
    /// the machine in a state somebody has to finish by hand, so it carries the path and the
    /// operating system's own words.
    Partial { root: String, error: String },
}

/// Delete a project's folder, and take it off the roster.
///
/// **The roster row goes first and the folder second, on purpose.** Off the roster nothing
/// schedules work into the folder (`autopilot_projects` selects on `mode IN ('shadow','active')`).
/// The other order could leave a half-deleted repository that a live project still points at.
/// The price is `Partial`: a removed row with a folder that would not go is visible and recoverable
/// by hand.
pub async fn delete_folder(
    pool: &SqlitePool,
    project_id: &str,
    forget_history: bool,
) -> sqlx::Result<Deleted> {
    let recorded: Option<Option<String>> =
        sqlx::query_scalar("SELECT project_root FROM autopilot_state WHERE project_id = ?")
            .bind(project_id)
            .fetch_optional(pool)
            .await?;
    let Some(recorded) = recorded else {
        return Ok(Deleted::NotRegistered);
    };

    // The recorded root, never a path from the request: no argument can name a directory.
    let root = match folder_check(pool, project_id, recorded.as_deref()).await? {
        Ok(root) => root,
        Err(refusal) => return Ok(Deleted::Refused(refusal)),
    };

    match remove(pool, project_id, forget_history).await? {
        Removed::Done { forgotten } => {
            let path = root.clone();
            let outcome = tokio::task::spawn_blocking(move || remove_tree(&path))
                .await
                .map_err(|error| {
                    sqlx::Error::Protocol(format!("the delete task failed: {error}"))
                })?;
            match outcome {
                Ok(()) => Ok(Deleted::Done { forgotten }),
                Err(error) => Ok(Deleted::Partial {
                    root: root.to_string_lossy().into_owned(),
                    error: error.to_string(),
                }),
            }
        }
        Removed::NotRegistered => Ok(Deleted::NotRegistered),
        Removed::Held(holds) => Ok(Deleted::Held(holds)),
        Removed::Referenced => Ok(Deleted::Refused(Unsafe::HistoryReferenced)),
    }
}

/// A recursive removal, with the two things the standard one does not do on this machine.
///
/// **Permissions in the way.** On Windows the obstacle is the read-only ATTRIBUTE: git marks
/// everything under `.git/objects` read-only and a plain removal fails with `Access is denied`, so
/// it is cleared on the way down. On Unix `unlink` consults the write bit of the DIRECTORY, not the
/// file, so only a directory missing its owner-write bit (`0o555`, as Go's module cache ships them)
/// needs widening. Both halves live in `prepare_for_removal`. A repository is the ordinary case.
///
/// **Junctions and symlinks.** `symlink_metadata` rather than `metadata`, and a link is unlinked,
/// never descended into: a `target` junction to a shared build dir would otherwise delete other
/// projects' build output while reporting one project's folder deleted.
fn remove_tree(path: &Path) -> std::io::Result<()> {
    let meta = std::fs::symlink_metadata(path)?;

    if meta.is_symlink() {
        // A directory symlink or junction is removed as a directory and a file symlink as a file.
        // Neither touches what it points at.
        return if meta.is_dir() {
            std::fs::remove_dir(path)
        } else {
            std::fs::remove_file(path)
        };
    }

    prepare_for_removal(path, &meta);

    if meta.is_dir() {
        for entry in std::fs::read_dir(path)? {
            remove_tree(&entry?.path())?;
        }
        std::fs::remove_dir(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Widens exactly what the removal needs, which differs by platform.
///
/// On Windows the read-only attribute blocks removal while set, so it is cleared.
///
/// On Unix `set_readonly(false)` would grant write to owner, group AND everybody (`0o444` becomes
/// `0o666`; clippy's `permissions_set_readonly_false`) and buys no deletion, since `unlink` only
/// consults the DIRECTORY's write bit. Files are left alone. A `0o555` directory can be walked but
/// not emptied, so it gets the owner's bits only; the process doing the deleting is the owner.
fn prepare_for_removal(path: &Path, meta: &std::fs::Metadata) {
    #[cfg(windows)]
    {
        let mut permissions = meta.permissions();
        if permissions.readonly() {
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            // Best effort: a permission that will not clear is reported by the removal below, in words
            // about the file that actually refused rather than about this attempt.
            let _ = std::fs::set_permissions(path, permissions);
        }
    }

    #[cfg(unix)]
    if meta.is_dir() {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        if mode & 0o700 != 0o700 {
            let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode | 0o700));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `foreign_keys` on, because `storage.rs` runs with it on: SQLite's default is off, which would
    /// test a different database from the daemon's.
    async fn pool() -> SqlitePool {
        // One database every connection shares, with foreign keys on — what `email::test_pool`
        // learned to ask for, and what `fresh_shared_pool` gives.
        crate::testdb::fresh_shared_pool().await
    }

    async fn register(pool: &SqlitePool, project_id: &str) {
        sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES (?, 'shadow')")
            .bind(project_id)
            .execute(pool)
            .await
            .unwrap();
    }

    async fn on_roster(pool: &SqlitePool, project_id: &str) -> bool {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM autopilot_state WHERE project_id = ?")
            .bind(project_id)
            .fetch_one(pool)
            .await
            .unwrap()
            > 0
    }

    /// The list is the destructive part, so the schema holds it honest: a migration adding a table
    /// keyed on `project_id` without touching this file would leave a forget that quietly keeps
    /// some history. This fails the day the migration lands.
    #[tokio::test]
    async fn every_project_scoped_table_is_listed() {
        let pool = pool().await;
        let live: Vec<String> = sqlx::query_scalar(
            "SELECT m.name
             FROM sqlite_master AS m
             JOIN pragma_table_info(m.name) AS c
             WHERE m.type = 'table' AND c.name = 'project_id' AND m.name != 'autopilot_state'
             ORDER BY m.name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();

        let listed: Vec<String> = PROJECT_SCOPED
            .iter()
            .map(|name| (*name).to_owned())
            .collect();
        assert_eq!(
            live, listed,
            "a table carrying project_id is missing from PROJECT_SCOPED (or listed and gone). \
             Decide whether it is part of a project's history, then add or remove it."
        );
    }

    /// The tables that belong to a project through a parent. `map_stamps` and `map_triage` carry no
    /// `project_id` on purpose, so a column scan misses them and the forget would leave them behind.
    /// This asks the schema which tables point at a project-scoped parent and requires each to
    /// have been considered. Self-references are excluded: the child is the same table as the parent.
    #[tokio::test]
    async fn every_child_of_a_project_scoped_table_is_listed() {
        let pool = pool().await;
        let owned: Vec<String> = PROJECT_SCOPED
            .iter()
            .map(|name| (*name).to_owned())
            .collect();

        let mut found: Vec<String> = Vec::new();
        let tables: Vec<String> = sqlx::query_scalar(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
             ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .unwrap();

        for table in tables {
            if owned.contains(&table) {
                continue;
            }
            let parents: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                r#"SELECT "table" FROM pragma_foreign_key_list('{table}')"#
            )))
            .fetch_all(&pool)
            .await
            .unwrap();
            if parents.iter().any(|parent| owned.contains(parent)) {
                found.push(table);
            }
        }

        // What the list holds, plus what it deliberately does not. `team_runs.director_run_id` and
        // `team_items.run_id` point INTO this history from outside it (a team is not a project's):
        // the case `Removed::Referenced` exists for. They are named so that a new table on this side,
        // a new way for a forget to be refused, has to be acknowledged.
        let listed: Vec<&str> = VIA_PARENT
            .iter()
            .map(|(child, _, _)| *child)
            .chain(["team_items", "team_runs"])
            .collect();
        let mut expected: Vec<String> = listed.iter().map(|name| (*name).to_owned()).collect();
        expected.sort();
        found.sort();

        assert_eq!(
            found, expected,
            "a table hangs off a project-scoped one and is in neither VIA_PARENT nor the excused \
             list. Decide whether the project owns it — if it does, forgetting must delete it; if \
             it does not, it will block the commit and `Removed::Referenced` is the answer."
        );
    }

    /// The default, and the one the owner asked for: the row goes, the record stays.
    #[tokio::test]
    async fn removing_keeps_the_history_unless_it_is_asked_to_forget() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        sqlx::query("INSERT INTO runs (project_id, prompt, status, created_at) VALUES ('alpha', 'go', 'done', '2026-01-01T00:00:00Z')")
            .execute(&pool)
            .await
            .unwrap();

        let removed = remove(&pool, "alpha", false).await.unwrap();
        assert!(matches!(removed, Removed::Done { forgotten: 0 }));
        assert!(!on_roster(&pool, "alpha").await);

        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE project_id = 'alpha'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            runs, 1,
            "the history is kept unless somebody says otherwise"
        );
    }

    /// A project, a job of that project, a run of that job, and one thing known at each of the two
    /// scopes the forget has to reach — plus the trail that says the run was briefed.
    ///
    async fn briefed_project(pool: &SqlitePool, project_id: &str) -> (i64, i64) {
        register(pool, project_id).await;
        let job: i64 = sqlx::query_scalar(
            "INSERT INTO jobs (project_id, project_root, status, max_items, created_at)
             VALUES (?, 'C:/tmp', 'done', 1, '2026-01-01T00:00:00Z') RETURNING id",
        )
        .bind(project_id)
        .fetch_one(pool)
        .await
        .unwrap();
        let run: i64 = sqlx::query_scalar(
            "INSERT INTO runs (project_id, job_id, prompt, status, created_at)
             VALUES (?, ?, 'go', 'done', '2026-01-01T00:00:00Z') RETURNING id",
        )
        .bind(project_id)
        .bind(job)
        .fetch_one(pool)
        .await
        .unwrap();

        for (scope_kind, scope_id, layer) in [
            ("project", project_id.to_owned(), "semantic"),
            ("job", job.to_string(), "working"),
        ] {
            let known: i64 = sqlx::query_scalar(
                "INSERT INTO knowledge
                   (layer, scope_kind, scope_id, source, kind, title, body, status, created_at)
                 VALUES (?, ?, ?, 'run', 'memory', 'a lesson', 'body', 'active',
                         '2026-01-01T00:00:00Z') RETURNING id",
            )
            .bind(layer)
            .bind(scope_kind)
            .bind(&scope_id)
            .fetch_one(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO knowledge_events (knowledge_id, from_status, to_status, note, at)
                 VALUES (?, 'proposed', 'active', 'approved by the owner', '2026-01-01T00:00:00Z')",
            )
            .bind(known)
            .execute(pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO run_knowledge
                   (run_id, knowledge_id, shown, s_fts, s_scope, s_structure, s_recency, s_use, at)
                 VALUES (?, ?, 1, 0.0, 1.0, 0.0, 0.0, 0.0, '2026-01-01T00:00:00Z')",
            )
            .bind(run)
            .bind(known)
            .execute(pool)
            .await
            .unwrap();
        }
        (job, run)
    }

    async fn count(pool: &SqlitePool, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(pool).await.unwrap()
    }

    /// Forgetting a project whose runs received a briefing must not fail at COMMIT with
    /// `Removed::Referenced`. `every_project_scoped_table_is_listed` cannot catch this: it filters on
    /// `c.name = 'project_id'`, which `run_knowledge` lacks.
    #[tokio::test]
    async fn forgetting_a_project_whose_runs_were_briefed_does_not_fail_at_commit() {
        let pool = pool().await;
        briefed_project(&pool, "alpha").await;

        let removed = remove(&pool, "alpha", true).await.unwrap();
        assert!(
            matches!(removed, Removed::Done { .. }),
            "the forget was refused rather than performed: {removed:?}"
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM run_knowledge").await,
            0,
            "the briefing trail of a forgotten project is still on record"
        );
    }

    /// The scope lives in two columns, so `DELETE ... WHERE project_id = ?` does not reach it.
    /// Machine-scoped rows are not a project's to forget.
    #[tokio::test]
    async fn forgetting_a_project_takes_its_project_scope_and_leaves_the_machine_alone() {
        let pool = pool().await;
        briefed_project(&pool, "alpha").await;
        briefed_project(&pool, "bravo").await;
        sqlx::query(
            "INSERT INTO knowledge
               (layer, scope_kind, scope_id, source, kind, title, body, status, created_at)
             VALUES ('semantic', 'machine', NULL, 'owner', 'prompt', 'about the house', 'body',
                     'active', '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        remove(&pool, "alpha", true).await.unwrap();

        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM knowledge WHERE scope_kind = 'project' AND scope_id = 'alpha'"
            )
            .await,
            0,
            "the project's own knowledge outlived the project"
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM knowledge WHERE scope_kind = 'machine'"
            )
            .await,
            1,
            "forgetting one project took what is known about the house"
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM knowledge WHERE scope_kind = 'project' AND scope_id = 'bravo'"
            )
            .await,
            1,
            "forgetting one project took another project's knowledge"
        );
    }

    /// Every `working` row is `scope_kind='job'`, `scope_id` is polymorphic (no FK), and neither list
    /// can say "delete where the job belongs to this project". Without a third form of DELETE the
    /// knowledge of a forgotten project's jobs stays for ever.
    #[tokio::test]
    async fn forgetting_a_project_also_takes_the_knowledge_of_its_jobs() {
        let pool = pool().await;
        let (alpha_job, _) = briefed_project(&pool, "alpha").await;
        let (bravo_job, _) = briefed_project(&pool, "bravo").await;

        remove(&pool, "alpha", true).await.unwrap();

        let left: Vec<String> = sqlx::query_scalar(
            "SELECT scope_id FROM knowledge WHERE scope_kind = 'job' ORDER BY scope_id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        assert_eq!(
            left,
            vec![bravo_job.to_string()],
            "what a forgotten project's jobs knew is still on record, or another project's went \
             with it (the forgotten job was {alpha_job})"
        );
    }

    /// One row of `knowledge_embeddings` for `knowledge_id`. Written here rather than through
    /// `embed::store_in`, which lives in nucleos-core above this crate; the vector's bytes do not
    /// matter to a forget, only that the row exists.
    async fn theme_row(pool: &SqlitePool, state: &str) -> i64 {
        sqlx::query_scalar(
            "INSERT INTO themes (name, state, model, dim, centroid, synthesis, synthesis_basis,
                                 synthesis_at, synthesis_model, created_at)
             VALUES ('t', ?, 'm', 3, zeroblob(12), 's', '[]', 't', 'm', 't') RETURNING id",
        )
        .bind(state)
        .fetch_one(pool)
        .await
        .unwrap()
    }

    async fn theme_member(pool: &SqlitePool, theme: i64, kind: &str, id: i64) {
        sqlx::query(
            "INSERT INTO theme_members (theme_id, member_kind, member_id, added_at)
             VALUES (?, ?, ?, 't')",
        )
        .bind(theme)
        .bind(kind)
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn project_knowledge_id(pool: &SqlitePool, project_id: &str) -> i64 {
        sqlx::query_scalar("SELECT id FROM knowledge WHERE scope_kind = 'project' AND scope_id = ?")
            .bind(project_id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn forgetting_a_project_nulls_the_centroid_and_drops_a_thin_proposed_theme() {
        let pool = pool().await;
        briefed_project(&pool, "alpha").await;
        briefed_project(&pool, "bravo").await;
        let alpha = project_knowledge_id(&pool, "alpha").await;
        let bravo = project_knowledge_id(&pool, "bravo").await;
        let acc = theme_row(&pool, "accepted").await;
        let prop = theme_row(&pool, "proposed").await;
        for (t, kind, id) in [
            (acc, "knowledge", alpha),
            (acc, "knowledge", bravo),
            (acc, "note", 1),
            (acc, "note", 2),
            (prop, "knowledge", alpha),
            (prop, "knowledge", bravo),
            (prop, "note", 1),
        ] {
            theme_member(&pool, t, kind, id).await;
        }
        remove(&pool, "alpha", true).await.unwrap();
        let centroid: Option<Vec<u8>> =
            sqlx::query_scalar("SELECT centroid FROM themes WHERE id = ?")
                .bind(acc)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(centroid, None);
        let left: Vec<i64> = sqlx::query_scalar("SELECT id FROM themes ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
        assert_eq!(left, vec![acc], "the proposed theme fell under 3 members");
        let orphans: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM theme_members WHERE theme_id = ?")
                .bind(prop)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(orphans, 0);
        let kept: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM theme_members WHERE theme_id = ?")
            .bind(acc)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(kept, 3, "the accepted theme keeps bravo and the notes");
    }

    #[tokio::test]
    async fn forgetting_a_project_leaves_themes_without_its_members_untouched() {
        let pool = pool().await;
        briefed_project(&pool, "alpha").await;
        briefed_project(&pool, "bravo").await;
        let bravo = project_knowledge_id(&pool, "bravo").await;
        let t = theme_row(&pool, "accepted").await;
        theme_member(&pool, t, "knowledge", bravo).await;
        theme_member(&pool, t, "note", 1).await;
        remove(&pool, "alpha", true).await.unwrap();
        let row: (Option<Vec<u8>>, Option<String>) =
            sqlx::query_as("SELECT centroid, synthesis FROM themes WHERE id = ?")
                .bind(t)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(row.0.is_some());
        assert_eq!(row.1.as_deref(), Some("s"));
    }

    #[tokio::test]
    async fn forgetting_a_project_clears_the_synthesis_of_a_theme_that_loses_a_member() {
        let pool = pool().await;
        briefed_project(&pool, "alpha").await;
        briefed_project(&pool, "bravo").await;
        let alpha = project_knowledge_id(&pool, "alpha").await;
        let bravo = project_knowledge_id(&pool, "bravo").await;
        let loses = theme_row(&pool, "accepted").await;
        let keeps = theme_row(&pool, "accepted").await;
        for (t, kind, id) in [
            (loses, "knowledge", alpha),
            (loses, "knowledge", bravo),
            (loses, "note", 1),
            (keeps, "knowledge", bravo),
            (keeps, "note", 1),
            (keeps, "note", 2),
        ] {
            theme_member(&pool, t, kind, id).await;
        }
        remove(&pool, "alpha", true).await.unwrap();
        let cleared: (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
        ) = sqlx::query_as(
            "SELECT synthesis, synthesis_basis, synthesis_at, synthesis_model
               FROM themes WHERE id = ?",
        )
        .bind(loses)
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(cleared, (None, None, None, None));
        let members: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM theme_members WHERE theme_id = ?")
                .bind(loses)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(members, 2, "the members of bravo and the note stay");
        let kept: Option<String> = sqlx::query_scalar("SELECT synthesis FROM themes WHERE id = ?")
            .bind(keeps)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(kept.as_deref(), Some("s"));
    }

    async fn store_vector(pool: &SqlitePool, knowledge_id: i64) {
        sqlx::query(
            "INSERT INTO knowledge_embeddings (knowledge_id, model, dim, vector, created_at)
             VALUES (?, 'test-model', 3, zeroblob(12), '2026-10-06T12:00:00+00:00')",
        )
        .bind(knowledge_id)
        .execute(pool)
        .await
        .unwrap();
    }

    /// A vector cannot outlive its knowledge row: the table has no `project_id` and no FK, so only
    /// the forget removes it.
    #[tokio::test]
    async fn forgetting_a_project_deletes_the_vectors_of_its_knowledge() {
        let pool = pool().await;
        briefed_project(&pool, "alpha").await;
        briefed_project(&pool, "bravo").await;

        let alpha_id: i64 = sqlx::query_scalar(
            "SELECT id FROM knowledge WHERE scope_kind = 'project' AND scope_id = 'alpha'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        let bravo_id: i64 = sqlx::query_scalar(
            "SELECT id FROM knowledge WHERE scope_kind = 'project' AND scope_id = 'bravo'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        store_vector(&pool, alpha_id).await;
        store_vector(&pool, bravo_id).await;

        remove(&pool, "alpha", true).await.unwrap();

        let left: Vec<i64> =
            sqlx::query_scalar("SELECT knowledge_id FROM knowledge_embeddings ORDER BY 1")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            left,
            vec![bravo_id],
            "the vector of a forgotten project's knowledge outlived it, or bravo's went with it"
        );
    }

    /// The job-scope arm of the vector DELETE: a job's knowledge has `scope_kind='job'` and a TEXT
    /// `scope_id`, so only the CAST subquery reaches its vector.
    #[tokio::test]
    async fn forgetting_a_project_deletes_the_vectors_of_its_jobs_knowledge() {
        let pool = pool().await;
        let (alpha_job, _) = briefed_project(&pool, "alpha").await;
        let (bravo_job, _) = briefed_project(&pool, "bravo").await;

        let mut ids = Vec::new();
        for job in [alpha_job, bravo_job] {
            let id: i64 = sqlx::query_scalar(
                "SELECT id FROM knowledge WHERE scope_kind = 'job' AND scope_id = ?",
            )
            .bind(job.to_string())
            .fetch_one(&pool)
            .await
            .unwrap();
            ids.push(id);
        }
        store_vector(&pool, ids[0]).await;
        store_vector(&pool, ids[1]).await;

        remove(&pool, "alpha", true).await.unwrap();

        let left: Vec<i64> =
            sqlx::query_scalar("SELECT knowledge_id FROM knowledge_embeddings ORDER BY 1")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            left,
            vec![ids[1]],
            "the vector of a forgotten project's job knowledge outlived it, or bravo's job's went with it"
        );
    }

    /// An observation with a vector, a failure mark and an event, like the ones the distiller writes.
    async fn put_observation(pool: &SqlitePool, scope_id: &str) -> i64 {
        let id: i64 = sqlx::query_scalar(
            "INSERT INTO knowledge (layer, scope_kind, scope_id, source, kind, title, body, status, created_at)
             VALUES ('episodic', 'observation', ?, 'distiller', 'memory', 't', 'b', 'observed',
                     '2026-10-22T00:00:00+00:00') RETURNING id",
        )
        .bind(scope_id)
        .fetch_one(pool)
        .await
        .unwrap();
        store_vector(pool, id).await;
        sqlx::query(
            "INSERT INTO knowledge_embed_failures (knowledge_id, model, failed_at) VALUES (?, 'test-model', 't')",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO knowledge_events (knowledge_id, from_status, to_status, note, at)
             VALUES (?, NULL, 'observed', 'created', 't')",
        )
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
        id
    }

    async fn observation_scopes(pool: &SqlitePool) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT scope_id FROM knowledge WHERE scope_kind = 'observation' ORDER BY scope_id",
        )
        .fetch_all(pool)
        .await
        .unwrap()
    }

    /// Exact shape `<project>:chat:<digits>`, compared with `=`/`substr`/`GLOB`, never `LIKE`: ids with
    /// `_`, `%` and `:` must not reach a neighbour, and neither must a nested `:chat:`.
    #[tokio::test]
    async fn forgetting_a_project_takes_exactly_its_chat_observations() {
        let pool = pool().await;
        for p in ["a", "a_b", "axb", "a%b", "a:chat:5"] {
            register(&pool, p).await;
        }
        for s in [
            "a:chat:5",
            "a:chat:5:chat:9",
            "axb:chat:7",
            "a_b:chat:2",
            "a%b:chat:3",
            "week:2026-W43",
            "-:chat:4",
            "a:chat:",
        ] {
            put_observation(&pool, s).await;
        }
        let ours = put_observation(&pool, "a:chat:6").await;

        remove(&pool, "a", true).await.unwrap();
        let left = observation_scopes(&pool).await;
        assert!(!left.contains(&"a:chat:5".into()) && !left.contains(&"a:chat:6".into()));
        for kept in [
            "a:chat:5:chat:9",
            "axb:chat:7",
            "a_b:chat:2",
            "a%b:chat:3",
            "week:2026-W43",
            "-:chat:4",
            "a:chat:",
        ] {
            assert!(
                left.contains(&kept.to_string()),
                "{kept} was taken by forgetting `a`"
            );
        }
        for table in [
            "knowledge_embeddings",
            "knowledge_embed_failures",
            "knowledge_events",
        ] {
            let orphans: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "SELECT COUNT(*) FROM {table} WHERE knowledge_id = {ours}"
            )))
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(orphans, 0, "{table} outlived the observation");
        }
        remove(&pool, "a_b", true).await.unwrap();
        remove(&pool, "a%b", true).await.unwrap();
        let left = observation_scopes(&pool).await;
        assert!(!left.contains(&"a_b:chat:2".into()) && !left.contains(&"a%b:chat:3".into()));
        assert!(
            left.contains(&"axb:chat:7".to_string()),
            "`_` or `%` matched the `x`"
        );
        remove(&pool, "a:chat:5", true).await.unwrap();
        assert!(
            !observation_scopes(&pool)
                .await
                .contains(&"a:chat:5:chat:9".into())
        );
    }

    /// A chat's candidates are plain `project` rows: the existing statements already take them.
    #[tokio::test]
    async fn forgetting_a_project_takes_its_chat_candidates_too() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        sqlx::query(
            "INSERT INTO knowledge (layer, scope_kind, scope_id, source, kind, title, body, status, created_at, distill_cause)
             VALUES ('semantic','project','alpha','distiller','memory','c','b','proposed','t','chat_exchanges')",
        )
        .execute(&pool)
        .await
        .unwrap();
        remove(&pool, "alpha", true).await.unwrap();
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM knowledge WHERE distill_cause = 'chat_exchanges'"
            )
            .await,
            0
        );
    }

    /// The history of those rows goes with them. Asserted directly: a miss would otherwise surface as
    /// a dangling-FK commit failure presenting as `Removed::Referenced`.
    #[tokio::test]
    async fn forgetting_a_project_leaves_no_history_of_the_knowledge_it_took() {
        let pool = pool().await;
        briefed_project(&pool, "alpha").await;
        briefed_project(&pool, "bravo").await;

        remove(&pool, "alpha", true).await.unwrap();

        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM knowledge_events").await,
            2,
            "the events of a forgotten project's knowledge outlived it, or bravo's went too"
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM knowledge_events AS e
                  WHERE NOT EXISTS (SELECT 1 FROM knowledge AS k WHERE k.id = e.knowledge_id)"
            )
            .await,
            0,
            "an event row points at knowledge that is gone"
        );
    }

    /// Dev time is project history and goes with the project; the file offsets are kept on purpose,
    /// so re-adding the folder does not re-ingest the old time from transcripts that still exist.
    #[tokio::test]
    async fn forgetting_a_project_takes_its_devtime_and_keeps_the_offsets() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        register(&pool, "bravo").await;
        let stamp = "2026-01-01T00:00:00.000Z";
        for id in ["alpha", "bravo"] {
            let session = format!("sess-{id}");
            let statements = [
                "INSERT INTO devtime_sessions (session_id, project_id, parser_version, updated_at)
                 VALUES (?1, ?2, 1, ?3)",
                "INSERT INTO devtime_turns (session_id, seq, started_at, ended_at, parser_version)
                 VALUES (?1, 0, ?3, ?3, 1)",
                "INSERT INTO devtime_messages (session_id, lane, message_id, first_at, last_at, parser_version)
                 VALUES (?1, 'main', 'm1', ?3, ?3, 1)",
                "INSERT INTO devtime_attempts (attempt_id, session_id, lane, tool_use_id, kind, tool_name, started_at, outcome, parser_version)
                 VALUES ('att-' || ?1, ?1, 'main', 'tu1', 'tool', 'Bash', ?3, 'ok', 1)",
                "INSERT INTO devtime_spans (session_id, lane, kind, started_at, ended_at, confidence, parser_version)
                 VALUES (?1, 'main', 'work', ?3, ?3, 'high', 1)",
                "INSERT INTO devtime_markers (session_id, lane, ts, kind, parser_version)
                 VALUES (?1, 'main', ?3, 'note', 1)",
                "INSERT INTO devtime_cwd_map (cwd, project_id, kind, resolved_at)
                 VALUES ('/work/' || ?2, ?2, 'project', ?3)",
                "INSERT INTO devtime_files (path, session_id, offset, parser_version, updated_at)
                 VALUES ('/t/' || ?1 || '.jsonl', ?1, 4096, 1, ?3)",
                "INSERT INTO devtime_findings (finding_key, project_id, session_id, scope, rule_id, rule_version,
                                               level, waste, lever, confidence, lane, started_at, ended_at,
                                               cost_ms, rules_version, parser_version)
                 VALUES ('fk-' || ?1, ?2, ?1, 'session', 'A1', 1, 'fact', 'rework', 'tests', 'high', 'main',
                         ?3, ?3, 1000, 'rv', 2)",
                "INSERT INTO devtime_findings (finding_key, project_id, session_id, scope, rule_id, rule_version,
                                               level, waste, lever, confidence, lane, started_at, ended_at,
                                               cost_ms, rules_version, parser_version)
                 VALUES ('fx-' || ?1, ?2, ?1, 'cross', 'F1', 1, 'fact', 'rework', 'tests', 'high', 'main',
                         ?3, ?3, 1000, 'rv', 2)",
                "INSERT INTO devtime_attempt_marks (attempt_id, session_id, verified, rules_version)
                 VALUES ('att-' || ?1, ?1, 'unknown', 'rv')",
                "INSERT INTO devtime_turn_stats (session_id, turn_seq, project_id, turn_class, started_at,
                                                 calls, active_ms, explained_ms, rules_version)
                 VALUES (?1, 0, ?2, 'small', ?3, 1, 1000, 0, 'rv')",
                // One mark names its session; the other judged a cross-session finding and names none.
                "INSERT INTO devtime_feedback (finding_key, rule_id, session_id, verdict, marked_at)
                 VALUES ('fk-' || ?1, 'A1', ?1, 'useful', ?3)",
                "INSERT INTO devtime_feedback (finding_key, rule_id, session_id, verdict, marked_at)
                 VALUES ('fx-' || ?1, 'F1', NULL, 'useful', ?3)",
            ];
            for sql in statements {
                sqlx::query(sql)
                    .bind(&session)
                    .bind(id)
                    .bind(stamp)
                    .execute(&pool)
                    .await
                    .unwrap();
            }
        }

        let removed = remove(&pool, "alpha", true).await.unwrap();
        assert!(matches!(removed, Removed::Done { .. }));

        for (table, key, alpha_left, bravo_left) in [
            ("devtime_sessions", "session_id", 0, 1),
            ("devtime_turns", "session_id", 0, 1),
            ("devtime_messages", "session_id", 0, 1),
            ("devtime_attempts", "session_id", 0, 1),
            ("devtime_spans", "session_id", 0, 1),
            ("devtime_markers", "session_id", 0, 1),
            ("devtime_cwd_map", "cwd", 0, 1),
            ("devtime_findings", "session_id", 0, 2),
            ("devtime_attempt_marks", "session_id", 0, 1),
            ("devtime_turn_stats", "session_id", 0, 1),
            ("devtime_feedback", "finding_key", 0, 1),
            ("devtime_feedback", "cross_key", 0, 1),
            // Kept on purpose: the offsets are what stop a re-added folder being re-ingested.
            ("devtime_files", "session_id", 1, 1),
        ] {
            for (id, expected) in [("alpha", alpha_left), ("bravo", bravo_left)] {
                let wanted = if key == "cwd" {
                    format!("/work/{id}")
                } else if key == "finding_key" {
                    format!("fk-sess-{id}")
                } else if key == "cross_key" {
                    format!("fx-sess-{id}")
                } else {
                    format!("sess-{id}")
                };
                let column = if key == "cross_key" {
                    "finding_key"
                } else {
                    key
                };
                let left: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                    "SELECT COUNT(*) FROM {table} WHERE {column} = ?"
                )))
                .bind(wanted)
                .fetch_one(&pool)
                .await
                .unwrap();
                assert_eq!(left, expected, "{table} rows left for {id}");
            }
        }

        let offset: i64 = sqlx::query_scalar(
            "SELECT offset FROM devtime_files WHERE path = '/t/sess-alpha.jsonl'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(offset, 4096, "the kept offset must be unchanged");
    }

    /// And when it IS asked, it takes the lot — including the tables no screen counts.
    #[tokio::test]
    async fn forgetting_clears_every_table_the_project_touched() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        register(&pool, "bravo").await;
        for id in ["alpha", "bravo"] {
            sqlx::query("INSERT INTO runs (project_id, prompt, status, created_at) VALUES (?, 'go', 'done', '2026-01-01T00:00:00Z')")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO scheduler_state (project_id, rule_name, last_fired_at) VALUES (?, 'tick', '2026-01-01T00:00:00Z')")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            // The three tables §alcada-por-projecto added. At the SQL level on purpose — this test
            // is about the shared `DELETE FROM {table} WHERE project_id = ?` loop, not about
            // `project_policy`'s functions, which have no reason to exist yet by the time this runs.
            sqlx::query("INSERT INTO project_shell_rules (project_id, prefix, verdict, created_at) VALUES (?, 'bash scripts/gates.sh', 'allow', '2026-01-01T00:00:00Z')")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO project_github_ops (project_id, op_kind, created_at) VALUES (?, 'run_list', '2026-01-01T00:00:00Z')")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO project_land_targets (project_id, branch, created_at) VALUES (?, 'master', '2026-01-01T00:00:00Z')")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }

        let removed = remove(&pool, "alpha", true).await.unwrap();
        assert!(matches!(removed, Removed::Done { forgotten } if forgotten == 5));

        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE project_id = 'alpha'")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(runs, 0);

        let shell_rules: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM project_shell_rules WHERE project_id = 'alpha'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(shell_rules, 0);

        let github_ops: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM project_github_ops WHERE project_id = 'alpha'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(github_ops, 0);

        let land_targets: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM project_land_targets WHERE project_id = 'alpha'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(land_targets, 0);

        // The other project is untouched.
        let theirs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM runs WHERE project_id = 'bravo'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(theirs, 1);

        let their_shell_rules: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM project_shell_rules WHERE project_id = 'bravo'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(their_shell_rules, 1);

        let their_github_ops: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM project_github_ops WHERE project_id = 'bravo'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(their_github_ops, 1);

        let their_land_targets: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM project_land_targets WHERE project_id = 'bravo'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(their_land_targets, 1);

        assert!(on_roster(&pool, "bravo").await);
    }

    /// A pending distillation is the project's history: forgetting the project must not leave a
    /// row that would later be distilled, and must not touch another project's queue.
    #[tokio::test]
    async fn forgetting_a_project_takes_its_distill_queue() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        register(&pool, "bravo").await;
        // Job ids are global, so each project gets its own (the unique index has no project_id).
        for (id, job_id) in [("alpha", 1_i64), ("bravo", 2_i64)] {
            sqlx::query(
                "INSERT INTO distill_queue (cause, project_id, job_id, status, attempts, created_at)
                 VALUES ('job_failed', ?, ?, 'pending', 0, '2026-01-01T00:00:00Z')",
            )
            .bind(id)
            .bind(job_id)
            .execute(&pool)
            .await
            .unwrap();
        }

        remove(&pool, "alpha", true).await.unwrap();

        let ours: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM distill_queue WHERE project_id = 'alpha'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(ours, 0, "a forgotten project's distill queue outlived it");
        let theirs: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM distill_queue WHERE project_id = 'bravo'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(theirs, 1, "forgetting alpha took bravo's distill queue");
    }

    /// An open capture request is the project's history: forgetting the project must not leave a
    /// question that could still be answered.
    #[tokio::test]
    async fn forgetting_a_project_takes_its_capture_requests() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        sqlx::query(
            "INSERT INTO capture_requests (job_id, project_id, causes, prompt_text, state, deadline, created_at)
             VALUES (7, ?, '[]', 'p', 'open', '2026-10-07T12:00:00+00:00', '2026-10-07T10:00:00+00:00')",
        )
        .bind("alpha")
        .execute(&pool)
        .await
        .unwrap();

        remove(&pool, "alpha", true).await.unwrap();

        let left: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM capture_requests")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(
            left, 0,
            "a forgotten project's capture requests outlived it"
        );
    }

    /// A project's configuration documents and their history are keyed by the text scope
    /// `project:<id>`, not by a `project_id` column. Forgetting the project takes them; another
    /// project's and the machine's stay. A plain removal (no forget) keeps them, like its neighbours.
    #[tokio::test]
    async fn forgetting_a_project_takes_its_settings_documents_and_leaves_the_machine_alone() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        register(&pool, "bravo").await;
        for scope in ["machine", "project:alpha", "project:bravo"] {
            sqlx::query(
                "INSERT INTO settings (scope, name, body_json, version, updated_at, updated_by)
                 VALUES (?, 'verify', '{}', 1, 'x', 'test')",
            )
            .bind(scope)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO settings_history (scope, name, version, body_json, written_at, written_by)
                 VALUES (?, 'verify', 1, '{}', 'x', 'test')",
            )
            .bind(scope)
            .execute(&pool)
            .await
            .unwrap();
        }

        remove(&pool, "alpha", false).await.unwrap();
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM settings").await,
            3,
            "removing without forgetting touched settings"
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM settings_history").await,
            3,
            "removing without forgetting touched settings_history"
        );

        register(&pool, "alpha").await;
        remove(&pool, "alpha", true).await.unwrap();
        for sql in [
            "SELECT scope FROM settings ORDER BY scope",
            "SELECT scope FROM settings_history ORDER BY scope",
        ] {
            let scopes: Vec<String> = sqlx::query_scalar(sql).fetch_all(&pool).await.unwrap();
            assert_eq!(
                scopes,
                ["machine", "project:bravo"],
                "forgetting alpha must take exactly its own documents: {sql}"
            );
        }
    }

    /// A task claim is the project's working history: forgetting the project takes its claims, their
    /// event log and the sessions that were registered for it, and leaves every other project's.
    #[tokio::test]
    async fn forgetting_a_project_takes_its_task_claims_and_their_history() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        register(&pool, "bravo").await;
        for project in ["alpha", "bravo"] {
            let task_id = sqlx::query(
                "INSERT INTO task_claims (project_id, task_key, kind, title, status, created_at)
                 VALUES (?, 'master-red', 'incident', 't', 'open', 'x')",
            )
            .bind(project)
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
            sqlx::query(
                "INSERT INTO task_claim_events (task_id, event, at) VALUES (?, 'created', 'x')",
            )
            .bind(task_id)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO task_sessions (session_id, project_id, worktree, last_seen)
                 VALUES (?, ?, '/w', 'x')",
            )
            .bind(format!("s-{project}"))
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO task_metrics
                     (id, project_id, source, size_class, requested_at, created_at, updated_at)
                 VALUES (?, ?, 'tree', 'small', 'x', 'x', 'x')",
            )
            .bind(format!("m-{project}"))
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO task_interventions (task_id, kind, at, source, source_ref)
                 VALUES (?, 'correction', 'x', 'prompt', 'r')",
            )
            .bind(format!("m-{project}"))
            .execute(&pool)
            .await
            .unwrap();
        }

        remove(&pool, "alpha", true).await.unwrap();

        for (table, expected) in [
            ("task_claims", 1_i64),
            ("task_claim_events", 1),
            ("task_sessions", 1),
            ("task_metrics", 1),
            ("task_interventions", 1),
        ] {
            let left: i64 =
                sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(
                left, expected,
                "{table}: alpha's rows must go and bravo's must stay"
            );
        }
        for sql in [
            "SELECT id FROM task_metrics",
            "SELECT task_id FROM task_interventions",
        ] {
            let kept: String = sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap();
            assert_eq!(kept, "m-bravo", "{sql}: the surviving row must be bravo's");
        }
    }

    /// Wake-ups owed to a project's launching sessions are its working history: forgetting the project
    /// takes them, and leaves another project's and the project-less ones.
    #[tokio::test]
    async fn forgetting_a_project_takes_its_session_wakes() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        register(&pool, "bravo").await;
        for (tree, project) in [("t-alpha", "alpha"), ("t-bravo", "bravo"), ("t-house", "")] {
            sqlx::query(
                "INSERT INTO session_wakes (tree_id, event, event_key, session_id, project_id, message, created_at, updated_at)
                 VALUES (?1, 'landed', 'landed', 's', ?2, 'm', 'x', 'x')",
            )
            .bind(tree)
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
        }

        remove(&pool, "alpha", true).await.unwrap();

        let left: Vec<String> =
            sqlx::query_scalar("SELECT tree_id FROM session_wakes ORDER BY tree_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(left, ["t-bravo", "t-house"]);
    }

    /// None of these tables can name a project, so each is reached through a parent: a spec, a node,
    /// a job or a tree's root. Another project's rows and the house's stay, and so does the budget of
    /// bravo's tree when one node inside it belongs to alpha.
    #[tokio::test]
    async fn forgetting_a_project_removes_its_spec_children_and_tree_rows() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        register(&pool, "bravo").await;

        for (spec, project) in [
            ("spec-alpha", Some("alpha")),
            ("spec-bravo", Some("bravo")),
            ("spec-house", None),
        ] {
            sqlx::query(
                "INSERT INTO specs (id, project_id, path, content_sha, created_at, updated_at)
                 VALUES (?1, ?2, ?1, 'sha', 'x', 'x')",
            )
            .bind(spec)
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO spec_criteria (spec_id, ordinal, text, spec_sha)
                 VALUES (?, 1, 't', 'sha')",
            )
            .bind(spec)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO spec_questions (id, spec_id, question, created_at)
                 VALUES (?1, ?1, 'q', 'x')",
            )
            .bind(spec)
            .execute(&pool)
            .await
            .unwrap();
        }

        for sql in [
            "INSERT INTO spec_deps (spec_id, depends_on) VALUES
                 ('spec-alpha', 'spec-bravo'),
                 ('spec-bravo', 'spec-alpha'),
                 ('spec-bravo', 'spec-house')",
            // The job roots have no `work_nodes` row: only `tree_jobs` knows whose they are.
            "INSERT INTO tree_jobs (id, root_node_id, project_id, goal, state, manifest, created_at, updated_at) VALUES
                 ('job-alpha', 'job-root-alpha', 'alpha', 'g', 's', '{}', 'x', 'x'),
                 ('job-bravo', 'job-root-bravo', 'bravo', 'g', 's', '{}', 'x', 'x'),
                 ('job-house', 'job-root-house', NULL, 'g', 's', '{}', 'x', 'x')",
            "INSERT INTO work_nodes (id, project_id, root_id, parent_id, depth, kind, title, goal, status, tree_job_id, created_at, updated_at) VALUES
                 ('root-alpha', 'alpha', 'root-alpha', NULL, 0, 'root', 't', 'g', 'running', NULL, 'x', 'x'),
                 ('leaf-alpha', 'alpha', 'root-alpha', 'root-alpha', 1, 'leaf', 't', 'g', 'running', NULL, 'x', 'x'),
                 ('linked-alpha', NULL, 'linked-alpha', NULL, 0, 'leaf', 't', 'g', 'running', 'job-alpha', 'x', 'x'),
                 ('root-bravo', 'bravo', 'root-bravo', NULL, 0, 'root', 't', 'g', 'running', NULL, 'x', 'x'),
                 ('alpha-in-bravo', 'alpha', 'root-bravo', 'root-bravo', 1, 'leaf', 't', 'g', 'running', NULL, 'x', 'x')",
            "INSERT INTO tree_transitions (node_id, transition, key, created_at) VALUES
                 ('job-root-alpha', 'close', 'k', 'x'),
                 ('root-alpha', 'close', 'k', 'x'),
                 ('leaf-alpha', 'close', 'k', 'x'),
                 ('linked-alpha', 'close', 'k', 'x'),
                 ('alpha-in-bravo', 'close', 'k', 'x'),
                 ('job-root-bravo', 'close', 'k', 'x'),
                 ('root-bravo', 'close', 'k', 'x'),
                 ('job-root-house', 'close', 'k', 'x')",
            "INSERT INTO tree_budgets (tree_id, created_at, updated_at) VALUES
                 ('job-root-alpha', 'x', 'x'),
                 ('root-alpha', 'x', 'x'),
                 ('job-root-bravo', 'x', 'x'),
                 ('root-bravo', 'x', 'x'),
                 ('job-root-house', 'x', 'x')",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }

        let removed = remove(&pool, "alpha", true).await.unwrap();
        assert!(
            matches!(removed, Removed::Done { .. }),
            "the forget was refused rather than performed: {removed:?}"
        );

        let rows = |sql: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, String>(sql)
                    .fetch_all(&pool)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(
            rows("SELECT id FROM specs ORDER BY id").await,
            ["spec-bravo", "spec-house"]
        );
        assert_eq!(
            rows("SELECT spec_id FROM spec_criteria ORDER BY spec_id").await,
            ["spec-bravo", "spec-house"]
        );
        assert_eq!(
            rows("SELECT spec_id FROM spec_questions ORDER BY spec_id").await,
            ["spec-bravo", "spec-house"]
        );
        assert_eq!(
            rows("SELECT spec_id || '>' || depends_on FROM spec_deps").await,
            ["spec-bravo>spec-house"],
            "an edge with a forgotten spec at either end must go, and no other"
        );
        assert_eq!(
            rows("SELECT id FROM tree_jobs ORDER BY id").await,
            ["job-bravo", "job-house"]
        );
        assert_eq!(
            rows("SELECT node_id FROM tree_transitions ORDER BY node_id").await,
            ["job-root-bravo", "job-root-house", "root-bravo"]
        );
        assert_eq!(
            rows("SELECT tree_id FROM tree_budgets ORDER BY tree_id").await,
            ["job-root-bravo", "job-root-house", "root-bravo"],
            "alpha's node inside bravo's tree must not take bravo's budget"
        );
    }

    /// A digest names jobs of several projects and its feed line quotes their headers, so it goes
    /// with any one of them; the other project's questions stay answerable.
    #[tokio::test]
    async fn forgetting_a_project_takes_the_digests_that_cite_its_jobs_and_their_feed_lines() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        register(&pool, "bravo").await;
        for (id, project) in [(7, "alpha"), (8, "bravo")] {
            sqlx::query(
                "INSERT INTO jobs (id, project_id, project_root, status, max_items, created_at)
                 VALUES (?, ?, '/tmp', 'failed', 3, 't')",
            )
            .bind(id)
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
            sqlx::query(
                "INSERT INTO capture_requests (job_id, project_id, causes, prompt_text, state, deadline, created_at, digest_id)
                 VALUES (?, ?, '[]', 'q', 'open', '2999-01-01T00:00:00+00:00', 't', 1)",
            )
            .bind(id)
            .bind(project)
            .execute(&pool)
            .await
            .unwrap();
        }
        // A digest of bravo alone must survive alpha's forget.
        sqlx::query("INSERT INTO capture_digests (id, day, job_ids, created_at) VALUES (1, '2026-10-07', '[7,8]', 't')")
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query("INSERT INTO capture_digests (id, day, job_ids, created_at) VALUES (2, '2026-10-08', '[8]', 't')")
            .execute(&pool)
            .await
            .unwrap();
        for id in [1, 2] {
            sqlx::query("INSERT INTO feed (project_id, kind, summary, subject, created_at) VALUES (NULL, 'capture_digest', 's', ?, 't')")
                .bind(format!("capture_digest:{id}"))
                .execute(&pool)
                .await
                .unwrap();
        }

        remove(&pool, "alpha", true).await.unwrap();

        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM capture_digests").await,
            1
        );
        let kept: String =
            sqlx::query_scalar("SELECT subject FROM feed WHERE kind = 'capture_digest'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(
            kept, "capture_digest:2",
            "the digest and its feed line go together, only the cited ones"
        );
        let requests: Vec<i64> =
            sqlx::query_scalar("SELECT job_id FROM capture_requests ORDER BY job_id")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(
            requests,
            vec![8],
            "bravo's question stays answerable; alpha's went with its project"
        );
    }

    /// A slot taken here is work in flight, and nothing is removed under it.
    #[tokio::test]
    async fn a_project_with_work_in_flight_is_not_removed() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        sqlx::query(
            "INSERT INTO project_slots (project_id, slot, owner_kind, owner_id, claimed_at)
             VALUES ('alpha', 0, 'run', 7, '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let removed = remove(&pool, "alpha", true).await.unwrap();
        match removed {
            Removed::Held(holding) => assert_eq!(holding.slots, 1),
            other => panic!("expected the removal to be refused, got {other:?}"),
        }
        // Refused means nothing happened, not "happened and then complained".
        assert!(on_roster(&pool, "alpha").await);
    }

    /// A checkout still on disk is a hold: deleting the `worktrees` row would strand a directory the
    /// janitor (which reads that table) could no longer find.
    #[tokio::test]
    async fn a_project_with_a_live_worktree_is_not_removed() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        sqlx::query(
            "INSERT INTO worktrees
                 (owner_kind, owner_id, project_id, project_root, path, branch, created_at)
             VALUES ('run', 7, 'alpha', 'C:/repos/alpha', 'C:/wt/alpha-7', 'wt/7', '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        match remove(&pool, "alpha", false).await.unwrap() {
            Removed::Held(holding) => assert_eq!((holding.slots, holding.worktrees), (0, 1)),
            other => panic!("expected the removal to be refused, got {other:?}"),
        }

        // A worktree that has been cleaned up is history and not a hold, so the same project comes
        // off the roster once its checkout is gone.
        sqlx::query("UPDATE worktrees SET removed_at = '2026-01-02T00:00:00Z' WHERE owner_id = 7")
            .execute(&pool)
            .await
            .unwrap();
        assert!(matches!(
            remove(&pool, "alpha", false).await.unwrap(),
            Removed::Done { .. }
        ));
    }

    /// A stamp goes with the decision it was put on: `map_stamps` has no `project_id`, so a forget
    /// built from a column scan would delete the decision and leave (or choke on) the stamp.
    #[tokio::test]
    async fn forgetting_takes_the_stamps_that_hang_off_a_decision() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        sqlx::query(
            "INSERT INTO map_decisions
                 (id, project_id, spec_slug, section, ordinal, text, kind, brain, extracted_at)
             VALUES (1, 'alpha', 'spec', 'A heading', 1, 'a decision', 'b', 'x',
                     '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO map_stamps (decision_id, verdict, stamped_at, code_digest)
             VALUES (1, 'settled', '2026-01-01T00:00:00Z', '')",
        )
        .execute(&pool)
        .await
        .unwrap();

        assert!(matches!(
            remove(&pool, "alpha", true).await.unwrap(),
            Removed::Done { .. }
        ));
        let stamps: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM map_stamps")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(stamps, 0);
    }

    /// A name nobody registered is a 404 and not a silent success.
    #[tokio::test]
    async fn removing_something_that_was_never_on_the_roster_says_so() {
        let pool = pool().await;
        assert!(matches!(
            remove(&pool, "ghost", true).await.unwrap(),
            Removed::NotRegistered
        ));
    }

    /// The record counts what the person is being asked to give up, in both of its two questions.
    #[tokio::test]
    async fn the_record_counts_what_is_there_and_what_is_holding_it() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        for _ in 0..3 {
            sqlx::query("INSERT INTO runs (project_id, prompt, status, created_at) VALUES ('alpha', 'go', 'done', '2026-01-01T00:00:00Z')")
                .execute(&pool)
                .await
                .unwrap();
        }
        sqlx::query(
            "INSERT INTO project_slots (project_id, slot, owner_kind, owner_id, claimed_at)
             VALUES ('alpha', 0, 'run', 7, '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let record = record(&pool, "alpha")
            .await
            .unwrap()
            .expect("alpha is registered");
        assert_eq!(record.forgets.runs, 3);
        assert_eq!(record.forgets.stamps, 0);
        assert_eq!(record.holds.slots, 1);
        assert_eq!(record.holds.worktrees, 0);
    }

    /* --------------------------------------------------------------- the folder -- */

    /// The blunt rule, meant to be blunt: refusing a legitimate `D:\work` costs a sentence, the
    /// other mistake costs a disk. A relative path resolves against the daemon's working directory.
    #[test]
    fn a_path_near_the_top_of_a_disk_is_never_deleted() {
        let nowhere = || Vec::<String>::new();
        assert!(too_big_beside(Path::new("C:/"), nowhere()));
        assert!(too_big_beside(Path::new("/"), nowhere()));
        assert!(too_big_beside(Path::new("C:/repos"), nowhere()));
        assert!(too_big_beside(Path::new("repos/alpha"), nowhere()));
        #[cfg(windows)]
        assert!(!too_big_beside(Path::new("C:/repos/alpha"), nowhere()));

        // A POSIX path is not absolute on Windows (`Path::is_absolute` wants a drive or UNC prefix),
        // so it is refused as if relative, which is the safe direction. The assertion is per platform.
        assert_eq!(
            too_big_beside(Path::new("/home/me/alpha"), nowhere()),
            cfg!(windows)
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_posix_path_near_the_top_of_a_disk_is_never_deleted() {
        let nowhere = || Vec::<String>::new();
        assert!(too_big_beside(Path::new("/repos"), nowhere()));
        assert!(!too_big_beside(Path::new("/repos/alpha"), nowhere()));
    }

    /// The home directory, and everything it is inside.
    ///
    /// `C:/Users` is the one that gets missed, and it takes every account with it. The home is
    /// handed in: the real one is unpredictable and mutating the environment is unsound.
    #[cfg(windows)]
    #[test]
    fn the_home_directory_and_its_parents_are_never_deleted() {
        let home = || vec!["C:/Users/someone".to_owned()];
        assert!(too_big_beside(Path::new("C:/Users/someone"), home()));
        assert!(too_big_beside(Path::new("C:/Users"), home()));
        assert!(!too_big_beside(Path::new("C:/Users/someone/repos"), home()));
    }

    #[cfg(unix)]
    #[test]
    fn the_posix_home_directory_and_its_parents_are_never_deleted() {
        let home = || vec!["/home/someone".to_owned()];
        assert!(too_big_beside(Path::new("/home/someone"), home()));
        assert!(too_big_beside(Path::new("/home"), home()));
        assert!(!too_big_beside(Path::new("/home/someone/repos"), home()));
    }

    /// A whole external disk, the shared account folder, installed apps and the system: refused by
    /// component matching alone, so this runs on every OS (`/x` parses as root + names on Windows).
    #[test]
    fn macos_disks_shared_apps_and_system_folders_are_never_deleted() {
        for refused in [
            "/Volumes/Backup",
            "/volumes/backup",
            "/Users/Shared",
            "/Applications",
            "/Applications/Xcode.app",
            "/Applications/Tools/thing",
            "/System",
            "/System/Library",
            "/System/Volumes/Data/x",
            "/Volumes/Backup/work/..",
        ] {
            assert!(macos_system_folder(Path::new(refused)), "{refused}");
        }
        for allowed in [
            "/Volumes/Backup/work",
            "/Users/Shared/work",
            "/Users/me/repos/alpha",
            "/opt/Applications/x",
            "C:/System/x",
            "repos/System",
        ] {
            assert!(!macos_system_folder(Path::new(allowed)), "{allowed}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn too_big_beside_refuses_the_macos_folders_and_keeps_projects_inside_a_disk() {
        let nowhere = || Vec::<String>::new();
        assert!(too_big_beside(Path::new("/Volumes/Backup"), nowhere()));
        assert!(too_big_beside(Path::new("/Users/Shared"), nowhere()));
        assert!(too_big_beside(Path::new("/Applications/X"), nowhere()));
        assert!(too_big_beside(Path::new("/System/Library"), nowhere()));
        assert!(!too_big_beside(
            Path::new("/Volumes/Backup/alpha"),
            nowhere()
        ));
    }

    /// A monorepo and one of its own packages, both on the roster: deleting the outer folder would
    /// leave the inner roster row pointing at nothing.
    async fn assert_a_folder_holding_another_project_is_refused(outer: &str, inner: &str) {
        let pool = pool().await;
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root)
             VALUES ('outer', 'shadow', ?)",
        )
        .bind(outer)
        .execute(&pool)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO autopilot_state (project_id, mode, project_root)
             VALUES ('inner', 'shadow', ?)",
        )
        .bind(inner)
        .execute(&pool)
        .await
        .unwrap();

        let refused = folder_check(&pool, "outer", Some(outer)).await.unwrap();
        assert_eq!(refused, Err(Unsafe::HoldsAnother("inner".into())));

        // The inner one is still deletable on its own: the outer project is not inside it.
        assert!(
            folder_check(&pool, "inner", Some(inner))
                .await
                .unwrap()
                .is_ok()
        );
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn a_folder_holding_another_registered_project_is_refused() {
        assert_a_folder_holding_another_project_is_refused(
            "C:/repos/mono",
            "C:/repos/mono/packages/inner",
        )
        .await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_posix_folder_holding_another_registered_project_is_refused() {
        assert_a_folder_holding_another_project_is_refused(
            "/repos/mono",
            "/repos/mono/packages/inner",
        )
        .await;
    }

    /// The real thing, on a real directory, including the file kind that defeats the standard call.
    ///
    /// Git marks everything under `.git/objects` read-only and `remove_dir_all` refuses such a file
    /// on Windows, so without clearing the attribute nearly every project folder would fail.
    #[tokio::test]
    async fn deleting_a_folder_takes_the_read_only_files_with_it() {
        let pool = pool().await;
        let holder = tempfile::tempdir().unwrap();
        let root = holder.path().join("alpha");
        std::fs::create_dir_all(root.join(".git/objects")).unwrap();
        let object = root.join(".git/objects/ab12");
        std::fs::write(&object, b"an object").unwrap();
        let mut readonly = std::fs::metadata(&object).unwrap().permissions();
        readonly.set_readonly(true);
        std::fs::set_permissions(&object, readonly).unwrap();

        sqlx::query("INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('alpha', 'shadow', ?)")
            .bind(root.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();

        let done = delete_folder(&pool, "alpha", false).await.unwrap();
        assert!(matches!(done, Deleted::Done { .. }), "got {done:?}");
        assert!(!root.exists());
        assert!(!on_roster(&pool, "alpha").await);
    }

    /// Held means nothing happened, including to the folder (no deleting under a running agent).
    #[tokio::test]
    async fn a_folder_is_not_deleted_under_work_that_is_still_running() {
        let pool = pool().await;
        let holder = tempfile::tempdir().unwrap();
        let root = holder.path().join("alpha");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("src.rs"), b"fn main() {}").unwrap();

        sqlx::query("INSERT INTO autopilot_state (project_id, mode, project_root) VALUES ('alpha', 'shadow', ?)")
            .bind(root.to_string_lossy().to_string())
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO project_slots (project_id, slot, owner_kind, owner_id, claimed_at)
             VALUES ('alpha', 0, 'run', 7, '2026-01-01T00:00:00Z')",
        )
        .execute(&pool)
        .await
        .unwrap();

        match delete_folder(&pool, "alpha", false).await.unwrap() {
            Deleted::Held(holds) => assert_eq!(holds.slots, 1),
            other => panic!("expected the delete to be refused, got {other:?}"),
        }
        assert!(
            root.join("src.rs").exists(),
            "nothing on the disk may be touched"
        );
        assert!(on_roster(&pool, "alpha").await);
    }

    /// A project with no folder named has nothing to delete, and says so rather than succeeding.
    #[tokio::test]
    async fn a_project_with_no_folder_has_nothing_to_delete() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        assert!(matches!(
            delete_folder(&pool, "alpha", false).await.unwrap(),
            Deleted::Refused(Unsafe::NoRoot)
        ));
        assert!(on_roster(&pool, "alpha").await, "a refusal removes nothing");
    }

    /// A project with nothing on record and a project that does not exist are different answers.
    ///
    /// Both count zero of everything, which is why the roster row is asked for rather than inferred.
    #[tokio::test]
    async fn a_project_with_no_history_is_not_a_project_that_does_not_exist() {
        let pool = pool().await;
        register(&pool, "fresh").await;

        let fresh = record(&pool, "fresh").await.unwrap();
        assert!(fresh.is_some());
        assert_eq!(fresh.unwrap().forgets.runs, 0);

        assert!(record(&pool, "ghost").await.unwrap().is_none());
    }

    /// Unlinking needs the parent directory's write bit, never the file's: `set_readonly(false)` on
    /// a `0o444` file writes `0o666` (write for group and world) and buys no deletion, so files
    /// must be left exactly as they are.
    #[cfg(unix)]
    #[test]
    fn preparing_a_read_only_file_never_widens_it() {
        use std::os::unix::fs::PermissionsExt;

        let holder = tempfile::tempdir().unwrap();
        let object = holder.path().join("ab12");
        std::fs::write(&object, b"an object").unwrap();
        std::fs::set_permissions(&object, std::fs::Permissions::from_mode(0o444)).unwrap();

        let meta = std::fs::symlink_metadata(&object).unwrap();
        prepare_for_removal(&object, &meta);

        let mode = std::fs::metadata(&object).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o444, "got {mode:o}");
    }

    /// A `0o555` directory (Go's module cache ships thousands) can be walked but not emptied, so
    /// the walk widens it for the owner only: `0o755`, not the `0o777` of `set_readonly(false)`.
    #[cfg(unix)]
    #[test]
    fn preparing_a_locked_directory_grants_only_its_owner() {
        use std::os::unix::fs::PermissionsExt;

        let holder = tempfile::tempdir().unwrap();
        let locked = holder.path().join("pkg");
        std::fs::create_dir(&locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o555)).unwrap();

        let meta = std::fs::symlink_metadata(&locked).unwrap();
        prepare_for_removal(&locked, &meta);

        let mode = std::fs::metadata(&locked).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "got {mode:o}");
    }

    /// Both halves at once, on a real tree: the narrow grant still deletes.
    ///
    /// A `0o444` file inside a `0o555` directory (a Go module cache) does not justify widening the
    /// file: the directory's owner-write bit is all unlinking needs.
    #[cfg(unix)]
    #[test]
    fn a_locked_tree_of_read_only_files_is_still_deleted() {
        use std::os::unix::fs::PermissionsExt;

        let holder = tempfile::tempdir().unwrap();
        let d = holder.path().join("d");
        std::fs::create_dir(&d).unwrap();
        let f = d.join("f");
        std::fs::write(&f, b"a module file").unwrap();
        // The file first and the directory second: writing into `d` is refused once `d` is locked.
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o444)).unwrap();
        std::fs::set_permissions(&d, std::fs::Permissions::from_mode(0o555)).unwrap();

        remove_tree(&d).unwrap();
        assert!(!d.exists(), "the locked tree is still there");
    }

    async fn lesson_row(
        pool: &SqlitePool,
        scope_kind: &str,
        scope_id: Option<&str>,
        evidence: &str,
        cause: Option<&str>,
    ) -> i64 {
        sqlx::query(
            "INSERT INTO knowledge (layer, scope_kind, scope_id, source, kind, title, body, evidence, distill_cause, status, created_at)
             VALUES ('semantic', ?, ?, 'distiller', 'memory', 't', 'b', ?, ?, 'active', '2026-10-20T00:00:00Z')",
        )
        .bind(scope_kind)
        .bind(scope_id)
        .bind(evidence)
        .bind(cause)
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }
    async fn present(pool: &SqlitePool, id: i64) -> bool {
        sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM knowledge WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
            > 0
    }
    fn refs(ids: &[i64]) -> String {
        format!(
            "[{}]",
            ids.iter()
                .map(|i| format!(r#"{{"t":"knowledge","id":{i}}}"#))
                .collect::<Vec<_>>()
                .join(",")
        )
    }

    /// A note reference has no project, so it never makes a lesson's evidence mixed: a lesson all
    /// alpha's goes with alpha even with a note beside it; its twin that also rests on bravo stays.
    #[tokio::test]
    async fn forgetting_a_project_deletes_a_lesson_whose_knowledge_evidence_is_all_its_own_even_with_note_refs()
     {
        let pool = pool().await;
        register(&pool, "alpha").await;
        let a = lesson_row(&pool, "project", Some("alpha"), "[]", None).await;
        let b = lesson_row(&pool, "project", Some("bravo"), "[]", None).await;
        let with_note = lesson_row(
            &pool,
            "machine",
            None,
            &format!(r#"[{{"t":"knowledge","id":{a}}},{{"t":"note","id":3}}]"#),
            Some("generalised"),
        )
        .await;
        let mixed = lesson_row(&pool, "machine", None, &refs(&[a, b]), Some("generalised")).await;
        remove(&pool, "alpha", true).await.unwrap();
        assert!(!present(&pool, with_note).await);
        assert!(present(&pool, mixed).await);
        assert!(present(&pool, b).await);
    }

    /// The observation arm uses the exact chat shape: a lesson resting only on `a:chat:5`'s (another
    /// project's) or a malformed scope's observations is not `a`'s to forget.
    #[tokio::test]
    async fn forgetting_a_project_keeps_a_lesson_resting_on_a_look_alike_observation_scope() {
        let pool = pool().await;
        register(&pool, "a").await;
        let other = put_observation(&pool, "a:chat:5:chat:9").await;
        let bad = put_observation(&pool, "a:chat:").await;
        let l1 = lesson_row(&pool, "machine", None, &refs(&[other]), Some("generalised")).await;
        let l2 = lesson_row(&pool, "machine", None, &refs(&[bad]), Some("generalised")).await;
        let own = put_observation(&pool, "a:chat:6").await;
        let l3 = lesson_row(&pool, "machine", None, &refs(&[own]), Some("generalised")).await;
        remove(&pool, "a", true).await.unwrap();
        assert!(present(&pool, l1).await && present(&pool, l2).await);
        assert!(!present(&pool, l3).await);
    }

    /// A chat observation and a general lesson are theme members too: forgetting their project takes
    /// them out of the theme and clears its synthesis.
    #[tokio::test]
    async fn forgetting_a_project_removes_its_observations_and_lessons_from_themes() {
        let pool = pool().await;
        register(&pool, "a").await;
        let obs = put_observation(&pool, "a:chat:6").await;
        let other = put_observation(&pool, "b:chat:1").await;
        let lesson = lesson_row(&pool, "machine", None, &refs(&[obs]), Some("generalised")).await;
        let theme = theme_row(&pool, "accepted").await;
        theme_member(&pool, theme, "knowledge", obs).await;
        theme_member(&pool, theme, "knowledge", lesson).await;
        theme_member(&pool, theme, "knowledge", other).await;
        remove(&pool, "a", true).await.unwrap();
        let members: Vec<i64> =
            sqlx::query_scalar("SELECT member_id FROM theme_members WHERE theme_id = ?")
                .bind(theme)
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(members, vec![other]);
        let synthesis: Option<String> =
            sqlx::query_scalar("SELECT synthesis FROM themes WHERE id = ?")
                .bind(theme)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(synthesis.is_none());
    }

    /// A general lesson whose `knowledge` evidence is ALL the forgotten project's goes with it; one
    /// that also rests on another project stays. The lesson is selected BEFORE its evidence rows are
    /// deleted: afterwards every id would look foreign and the lesson would read as mixed.
    #[tokio::test]
    async fn forgetting_a_project_selects_its_general_lessons_before_deleting_their_evidence() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        let a1 = lesson_row(&pool, "project", Some("alpha"), "[]", None).await;
        let a2 = lesson_row(&pool, "project", Some("alpha"), "[]", None).await;
        let a3 = lesson_row(&pool, "observation", Some("alpha:chat:4"), "[]", None).await;
        let b1 = lesson_row(&pool, "project", Some("bravo"), "[]", None).await;
        let only_alpha = lesson_row(
            &pool,
            "machine",
            None,
            &refs(&[a1, a2, a3]).replace(']', r#",{"t":"note","id":9}]"#),
            Some("generalised"),
        )
        .await;
        let mixed = lesson_row(
            &pool,
            "machine",
            None,
            &refs(&[a1, b1]),
            Some("generalised"),
        )
        .await;
        let not_general =
            lesson_row(&pool, "machine", None, &refs(&[a1]), Some("job_failed")).await;
        let no_evidence = lesson_row(&pool, "machine", None, "[]", Some("generalised")).await;
        store_vector(&pool, only_alpha).await;

        remove(&pool, "alpha", true).await.unwrap();

        assert!(
            !present(&pool, only_alpha).await,
            "a lesson resting only on alpha's rows outlived them"
        );
        let vectors: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM knowledge_embeddings WHERE knowledge_id = ?")
                .bind(only_alpha)
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(vectors, 0);
        for kept in [mixed, not_general, no_evidence, b1] {
            assert!(present(&pool, kept).await, "{kept} should stay");
        }
    }

    #[tokio::test]
    async fn keeping_the_history_keeps_every_general_lesson() {
        let pool = pool().await;
        register(&pool, "alpha").await;
        let a1 = lesson_row(&pool, "project", Some("alpha"), "[]", None).await;
        let g = lesson_row(&pool, "machine", None, &refs(&[a1]), Some("generalised")).await;
        remove(&pool, "alpha", false).await.unwrap();
        assert!(present(&pool, g).await);
    }
}
