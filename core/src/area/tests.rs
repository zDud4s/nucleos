use super::*;
use sqlx::SqlitePool;

async fn pool() -> SqlitePool {
    crate::testdb::fresh_pool().await
}

#[tokio::test]
async fn migration_seeds_three_areas_and_the_new_tables() {
    let pool = pool().await;
    let slugs: Vec<String> = sqlx::query_scalar("SELECT slug FROM areas ORDER BY slug")
        .fetch_all(&pool)
        .await
        .unwrap();
    assert_eq!(slugs, ["coding", "research", "review"]);
    for sql in [
        "SELECT COUNT(*) FROM area_study_queue",
        "SELECT COUNT(*) FROM area_exam_tasks",
        "SELECT COUNT(*) FROM area_exam_results",
    ] {
        let n: i64 = sqlx::query_scalar(sql).fetch_one(&pool).await.unwrap();
        assert_eq!(n, 0);
    }
    sqlx::query("SELECT area FROM agents LIMIT 1")
        .fetch_optional(&pool)
        .await
        .unwrap();
    sqlx::query("SELECT team_run_id FROM distill_queue LIMIT 1")
        .fetch_optional(&pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn two_team_end_rows_for_different_team_runs_both_insert() {
    let pool = pool().await;
    // Same cause, every other id NULL: only team_run_id differs.
    for run in ["tr-1", "tr-2"] {
        sqlx::query(
            "INSERT OR IGNORE INTO distill_queue (cause, project_id, team_run_id, status, not_before, created_at)
             VALUES ('team_run_ended', 'p', ?, 'pending', 't', 't')",
        )
        .bind(run)
        .execute(&pool)
        .await
        .unwrap();
    }
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM distill_queue WHERE cause = 'team_run_ended'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(n, 2, "the unique key must include team_run_id");
    // The same team run twice is still one row.
    sqlx::query(
        "INSERT OR IGNORE INTO distill_queue (cause, project_id, team_run_id, status, not_before, created_at)
         VALUES ('team_run_ended', 'p', 'tr-1', 'pending', 't', 't')",
    )
    .execute(&pool)
    .await
    .unwrap();
    let n: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM distill_queue WHERE cause = 'team_run_ended'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn the_backfill_statements_set_the_area_of_package_agents_by_package_ref_prefix() {
    let pool = pool().await;
    for (id, r) in [
        ("coder", "coder@1.2.0"),
        ("reviewer", "reviewer@1.0.0"),
        ("researcher", "researcher@0.3.0"),
        ("other", "other@1.0.0"),
    ] {
        sqlx::query(
            "INSERT INTO agents (id, name, speciality, prompt, engine, capabilities, source, package_ref, created_at, updated_at)
             VALUES (?, ?, 's', 'p', NULL, '[]', 'package', ?, 't', 't')",
        )
        .bind(id)
        .bind(id)
        .bind(r)
        .execute(&pool)
        .await
        .unwrap();
    }
    // Re-run only the UPDATE lines of the migration: the CREATE/INSERT lines are not idempotent.
    for line in include_str!("../../migrations/0357_areas.sql")
        .lines()
        .filter(|l| l.starts_with("UPDATE agents"))
    {
        sqlx::query(line).execute(&pool).await.unwrap();
    }
    let area = |id: &'static str| {
        let pool = pool.clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>("SELECT area FROM agents WHERE id = ?")
                .bind(id)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(area("coder").await.as_deref(), Some("coding"));
    assert_eq!(area("reviewer").await.as_deref(), Some("review"));
    assert_eq!(area("researcher").await.as_deref(), Some("research"));
    assert_eq!(area("other").await, None);
}

async fn insert_agent(pool: &SqlitePool, id: &str, source: &str) {
    sqlx::query(
        "INSERT INTO agents
           (id, name, speciality, prompt, engine, capabilities, source, package_ref, created_at, updated_at)
         VALUES (?, ?, 's', 'p', NULL, '[]', ?, ?, 't', 't')",
    )
    .bind(id)
    .bind(id)
    .bind(source)
    .bind((source == "package").then(|| format!("pkg/{id}")))
    .execute(pool)
    .await
    .unwrap();
}

async fn insert_row(pool: &SqlitePool, scope_id: &str, status: &str, trial: i64) {
    sqlx::query(
        "INSERT INTO knowledge
           (layer, scope_kind, scope_id, source, kind, title, body, status, trial, created_at)
         VALUES ('procedural', 'area', ?, 'owner', 'memory', 't', 'b', ?, ?, '2026-11-30T00:00:00+00:00')",
    )
    .bind(scope_id)
    .bind(status)
    .bind(trial)
    .execute(pool)
    .await
    .unwrap();
}

/// A deterministic embedder: "coding"/"programming" texts point one way, "legal" another, the rest
/// a third, so only the intended pairs are similar.
struct Stub;

#[async_trait::async_trait]
impl crate::embed::Embedder for Stub {
    fn model(&self) -> &str {
        "stub"
    }
    async fn embed(&self, text: &str) -> std::io::Result<Vec<f32>> {
        Ok(if text.contains("coding") || text.contains("programming") {
            vec![1.0, 0.0, 0.0]
        } else if text.contains("legal") {
            vec![0.0, 0.0, 1.0]
        } else {
            vec![0.0, 1.0, 0.0]
        })
    }
}

#[tokio::test]
async fn area_of_is_none_for_null_unknown_agent_and_deleted_area() {
    let pool = pool().await;
    assert_eq!(area_of(&pool, "nobody").await.unwrap(), None);
    insert_agent(&pool, "a", "user").await;
    assert_eq!(area_of(&pool, "a").await.unwrap(), None);
    sqlx::query("UPDATE agents SET area = 'ghost' WHERE id = 'a'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(area_of(&pool, "a").await.unwrap(), None);
    sqlx::query("UPDATE agents SET area = 'coding' WHERE id = 'a'")
        .execute(&pool)
        .await
        .unwrap();
    assert_eq!(
        area_of(&pool, "a").await.unwrap().as_deref(),
        Some("coding")
    );
}

#[tokio::test]
async fn ensure_area_creates_once() {
    let pool = pool().await;
    assert!(ensure_area(&pool, "legal", "Legal").await.unwrap());
    assert!(!ensure_area(&pool, "legal", "Legal").await.unwrap());
    assert_eq!(list_areas(&pool).await.unwrap().len(), 4);
    assert_eq!(
        get_area(&pool, "legal")
            .await
            .unwrap()
            .unwrap()
            .display_name,
        "Legal"
    );
    assert_eq!(get_area(&pool, "nope").await.unwrap(), None);
}

#[test]
fn slugs_are_normalised() {
    assert_eq!(
        normalise_slug(" Legal Review ").as_deref(),
        Some("legal-review")
    );
    assert_eq!(
        normalise_slug("data_science").as_deref(),
        Some("data-science")
    );
    assert_eq!(normalise_slug("x"), None);
    assert_eq!(normalise_slug(&"a".repeat(41)), None);
}

#[tokio::test]
async fn programming_resolves_to_coding_and_a_distinct_slug_stays_new() {
    let pool = pool().await;
    let e = Stub;
    assert_eq!(
        nearest_existing_area_with(&pool, Some(&e), "programming")
            .await
            .unwrap()
            .as_deref(),
        Some("coding")
    );
    assert_eq!(
        nearest_existing_area_with(&pool, Some(&e), "legal")
            .await
            .unwrap(),
        None
    );
    assert_eq!(
        nearest_existing_area_with(&pool, None, "programming")
            .await
            .unwrap(),
        None
    );
}

#[tokio::test]
async fn set_agent_area_checks_both_ends() {
    let pool = pool().await;
    assert!(matches!(
        set_agent_area(&pool, "nobody", Some("coding")).await,
        Err(SetAreaError::NoSuchAgent)
    ));
    insert_agent(&pool, "a", "user").await;
    assert!(matches!(
        set_agent_area(&pool, "a", Some("ghost")).await,
        Err(SetAreaError::NoSuchArea)
    ));
    set_agent_area(&pool, "a", Some("coding")).await.unwrap();
    assert_eq!(
        area_of(&pool, "a").await.unwrap().as_deref(),
        Some("coding")
    );
    assert_eq!(agents_in_area(&pool, "coding").await.unwrap(), ["a"]);
    assert_eq!(
        areas_of_all(&pool)
            .await
            .unwrap()
            .get("a")
            .map(String::as_str),
        Some("coding")
    );
    set_agent_area(&pool, "a", None).await.unwrap();
    assert_eq!(area_of(&pool, "a").await.unwrap(), None);
}

#[tokio::test]
async fn counts_split_permanent_from_trial() {
    let pool = pool().await;
    insert_row(&pool, "coding", "active", 0).await;
    insert_row(&pool, "coding", "active", 0).await;
    insert_row(&pool, "coding", "active", 1).await;
    insert_row(&pool, "coding", "reverted", 0).await;
    insert_row(&pool, "review", "active", 0).await;
    assert_eq!(permanent_count(&pool, "coding").await.unwrap(), 2);
    assert_eq!(trial_rows(&pool, "coding").await.unwrap(), 1);
}

#[tokio::test]
async fn a_package_install_sets_the_area_only_when_unset() {
    let pool = pool().await;
    insert_agent(&pool, "a", "package").await;
    set_package_area(&pool, "a", "coder").await.unwrap();
    assert_eq!(
        area_of(&pool, "a").await.unwrap().as_deref(),
        Some("coding")
    );
    set_agent_area(&pool, "a", Some("review")).await.unwrap();
    set_package_area(&pool, "a", "coder").await.unwrap();
    assert_eq!(
        area_of(&pool, "a").await.unwrap().as_deref(),
        Some("review")
    );
    insert_agent(&pool, "b", "package").await;
    set_package_area(&pool, "b", "mystery").await.unwrap();
    assert_eq!(area_of(&pool, "b").await.unwrap(), None);
}

use super::classify::{classify_speciality, classify_user_agents};

/// F2 R2.4: the startup step copies the craft principles as permanent seed rows, once, and a row
/// the owner removed stays removed.
#[tokio::test]
async fn the_startup_step_seeds_each_area_once_and_a_removed_principle_stays_removed() {
    let pool = pool().await;
    classify_user_agents(&pool).await.unwrap();

    for slug in ["coding", "review", "research"] {
        assert!(permanent_count(&pool, slug).await.unwrap() > 0, "{slug}");
    }
    let wrong: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM knowledge
         WHERE scope_kind = 'area' AND (trial <> 0 OR source <> 'seed' OR status <> 'active'
               OR length(body) > 280)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(wrong, 0);

    sqlx::query(
        "UPDATE knowledge SET status = 'reverted'
         WHERE id = (SELECT MIN(id) FROM knowledge WHERE scope_kind = 'area')",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(seed_craft_principles(&pool).await.unwrap(), 0);
}

#[test]
fn speciality_keywords_pick_an_area() {
    assert_eq!(classify_speciality("programador Rust"), Some("coding"));
    assert_eq!(
        classify_speciality("reads contracts and flags what binds us"),
        None
    );
    // First match wins: coding is ahead of review in the table.
    assert_eq!(classify_speciality("code reviewer"), Some("coding"));
    assert_eq!(
        classify_speciality("independent audit of claims"),
        Some("review")
    );
}

#[test]
fn keywords_match_only_at_word_starts() {
    assert_eq!(classify_speciality("Trust and safety"), None);
    assert_eq!(classify_speciality("Decoder ring collector"), None);
    assert_eq!(classify_speciality("Senior developer"), Some("coding"));
    assert_eq!(classify_speciality("Code reviewer"), Some("coding"));
    assert_eq!(classify_speciality("QA lead"), Some("review"));
}

#[tokio::test]
async fn classification_runs_once_and_never_touches_set_areas() {
    let pool = pool().await;
    for (id, speciality, area) in [
        ("rustacean", "rust developer", None),
        ("lawyer", "reads contracts", None),
        ("owner-set", "rust developer", Some("review")),
    ] {
        insert_agent(&pool, id, "user").await;
        sqlx::query("UPDATE agents SET speciality = ?, area = ? WHERE id = ?")
            .bind(speciality)
            .bind(area)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    insert_agent(&pool, "pkg", "package").await;
    sqlx::query("UPDATE agents SET speciality = 'rust developer' WHERE id = 'pkg'")
        .execute(&pool)
        .await
        .unwrap();

    assert_eq!(classify_user_agents(&pool).await.unwrap(), 1);
    assert_eq!(classify_user_agents(&pool).await.unwrap(), 0);

    assert_eq!(
        area_of(&pool, "rustacean").await.unwrap().as_deref(),
        Some("coding")
    );
    assert_eq!(area_of(&pool, "lawyer").await.unwrap(), None);
    assert_eq!(
        area_of(&pool, "owner-set").await.unwrap().as_deref(),
        Some("review")
    );
    assert_eq!(area_of(&pool, "pkg").await.unwrap(), None);
}

#[tokio::test]
async fn a_user_agent_created_at_runtime_is_classified_without_a_restart() {
    let pool = pool().await;
    let created = crate::agent::create(
        &pool,
        crate::agent::AgentRequest {
            name: "Rusty".into(),
            speciality: "rust developer".into(),
            prompt: "p".into(),
            engine: None,
            model: None,
            capabilities: vec![],
        },
    )
    .await
    .unwrap();
    assert_eq!(area_of(&pool, &created.id).await.unwrap(), None);
    assert!(
        super::classify::classify_user_agent(&pool, &created.id)
            .await
            .unwrap()
    );
    assert_eq!(
        area_of(&pool, &created.id).await.unwrap().as_deref(),
        Some("coding")
    );
    // An area now set (by the owner or a first pass) is never overwritten by a later edit.
    sqlx::query("UPDATE agents SET area = 'review', speciality = 'rust developer' WHERE id = ?")
        .bind(&created.id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(
        !super::classify::classify_user_agent(&pool, &created.id)
            .await
            .unwrap()
    );
    assert_eq!(
        area_of(&pool, &created.id).await.unwrap().as_deref(),
        Some("review")
    );
}

use super::block::{block_for_agent, build_block, build_block_with, record_shown, truncate_chars};

async fn seed_area_row(
    pool: &SqlitePool,
    slug: &str,
    title: &str,
    body: &str,
    trial: bool,
    created_at: &str,
) -> i64 {
    sqlx::query(
        "INSERT INTO knowledge
           (layer, scope_kind, scope_id, source, kind, title, body, status, trial, trial_started_at, created_at)
         VALUES ('semantic', 'area', ?, 'seed', 'memory', ?, ?, 'active', ?, ?, ?)",
    )
    .bind(slug)
    .bind(title)
    .bind(body)
    .bind(i64::from(trial))
    .bind(trial.then_some(created_at))
    .bind(created_at)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid()
}

async fn exam(pool: &SqlitePool, knowledge_id: i64, with: f64, without: f64) {
    for (condition, score) in [("with", with), ("without", without)] {
        sqlx::query(
            "INSERT INTO area_exam_results (knowledge_id, task_id, round, condition, score, created_at, protocol_version, subject_agent_id, principle_knowledge_id, runner, model, prompt_hash, principle_hash, pair_seq, pair_order, arm_pos, seed, context_hash)
             VALUES (?, 1, 1, ?, ?, 't', ?, 'subject', 1, 'runner', 'model', 'prompt', ?, 1, 'with_first', ?, 0, 'ctx')",
        )
        .bind(knowledge_id)
        .bind(condition)
        .bind(score)
        .bind(exam::EXAM_PROTOCOL_VERSION)
        .bind(if condition == "with" { Some("hash") } else { None::<&str> })
        .bind(if condition == "with" { 1_i64 } else { 2 })
        .execute(pool)
        .await
        .unwrap();
    }
}

/// The permanent part of a block: up to the first trial line or the titles-only index.
fn permanent_part(text: &str) -> &str {
    let end = ["(on trial) ", "More principles"]
        .iter()
        .filter_map(|marker| text.find(marker))
        .min()
        .unwrap_or(text.len());
    text[..end].trim_end()
}

#[tokio::test]
async fn thirty_long_principles_are_capped_by_the_budget_with_an_index_for_the_rest() {
    let pool = pool().await;
    let body = "é".repeat(600);
    for i in 1..=30 {
        let id = seed_area_row(
            &pool,
            "coding",
            &format!("p{i:02}"),
            &body,
            false,
            "2026-11-30T00:00:00+00:00",
        )
        .await;
        // Gain favours p01..p08; green rate is set in the opposite order to prove it is ignored.
        exam(&pool, id, if i <= 8 { 0.9 } else { 0.5 }, 0.4).await;
        sqlx::query("UPDATE knowledge SET green_count = ?, outcome_count = ? WHERE id = ?")
            .bind(i)
            .bind(i)
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
    }
    let block = build_block(&pool, "coding", "anything").await.unwrap();
    // 280-char principles: the 2000-char budget fits fewer than AREA_TOP_N of them.
    let shown = block.shown_ids.len();
    assert!(
        shown > 0 && shown < AREA_TOP_N,
        "the budget did not bind: {shown}"
    );
    for line in block
        .text
        .lines()
        .filter(|l| l.starts_with("- p") && l.contains(": "))
    {
        assert!(line.split_once(": ").unwrap().1.chars().count() <= AREA_PRINCIPLE_CHARS);
    }
    assert!(permanent_part(&block.text).chars().count() <= AREA_TOP_CHARS);
    // Shown bodies plus the title of every other one; no promise of a full-text lookup is made.
    assert_eq!(block.text.matches("\n- p").count(), 30);
    assert!(block.text.contains("p09") && block.text.contains("p30"));
    assert!(!block.text.contains("Ask for the full text"));
    // The first line is a highest-gain row (p01..p08), not a high green-rate one.
    let first = block.text.lines().nth(1).unwrap();
    assert!(
        ["p01", "p02", "p03", "p04", "p05", "p06", "p07", "p08"]
            .iter()
            .any(|t| first.starts_with(&format!("- {t}:"))),
        "{first}"
    );
}

#[tokio::test]
async fn short_principles_stop_at_the_top_eight() {
    let pool = pool().await;
    for i in 1..=30 {
        seed_area_row(
            &pool,
            "coding",
            &format!("p{i:02}"),
            "short body",
            false,
            "2026-11-30T00:00:00+00:00",
        )
        .await;
    }
    let block = build_block(&pool, "coding", "anything").await.unwrap();
    assert_eq!(block.shown_ids.len(), AREA_TOP_N);
    // 8 bodies plus the titles of the 22 remaining.
    assert_eq!(block.text.matches("\n- p").count(), 30);
    assert_eq!(block.text.matches(": short body").count(), AREA_TOP_N);
    let index = block
        .text
        .split_once("More principles (titles only):")
        .unwrap()
        .1;
    assert_eq!(index.matches("\n- p").count(), 22);
    assert!(!index.contains(':'));
}

/// F2 acceptance: 30 permanent give exactly the 8 strongest, an index of 22 and at most 3 trial
/// lines, and the run records what was shown.
#[tokio::test]
async fn thirty_permanent_give_the_eight_strongest_an_index_of_22_and_three_trial_lines() {
    let pool = pool().await;
    let at = "2026-11-30T00:00:00+00:00";
    let mut strongest = Vec::new();
    for i in 1..=30 {
        let id = seed_area_row(&pool, "coding", &format!("p{i:02}"), "short", false, at).await;
        // The strongest are the LAST eight inserted, so neither id nor insert order explains it.
        let gain = if i > 22 { 0.9 } else { 0.5 };
        exam(&pool, id, gain, 0.4).await;
        if i > 22 {
            strongest.push(id);
        }
    }
    let mut trial = Vec::new();
    for day in 1..=5 {
        let at = format!("2026-11-0{day}T00:00:00+00:00");
        trial.push(seed_area_row(&pool, "coding", &format!("t{day}"), "new", true, &at).await);
    }

    let block = build_block_with(&pool, "coding", "x", true).await.unwrap();

    assert_eq!(&block.shown_ids[..AREA_TOP_N], &strongest[..]);
    assert_eq!(&block.shown_ids[AREA_TOP_N..], &trial[..AREA_TRIAL_LINES]);
    assert!(permanent_part(&block.text).chars().count() <= AREA_TOP_CHARS);
    let index = block.text.split("(titles only):").nth(1).unwrap();
    assert_eq!(index.matches("\n- p").count(), 22);

    let run_id = sqlx::query(
        "INSERT INTO runs (prompt, status, mode, created_at) VALUES ('p', 'running', 'worktree', 't')",
    )
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_rowid();
    record_shown(&pool, run_id, &block.shown_ids).await.unwrap();
    let mut got: Vec<i64> =
        sqlx::query_scalar("SELECT knowledge_id FROM run_knowledge WHERE run_id = ? AND shown = 1")
            .bind(run_id)
            .fetch_all(&pool)
            .await
            .unwrap();
    got.sort_unstable();
    let mut want = block.shown_ids.clone();
    want.sort_unstable();
    assert_eq!(got, want);
}

/// F1: the registry's columns, and no CHECK that would refuse the `area` scope of `knowledge`.
#[tokio::test]
async fn the_areas_table_has_its_columns_and_knowledge_scope_kind_has_no_check() {
    let pool = pool().await;
    let columns: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, pk FROM pragma_table_info('areas')")
            .fetch_all(&pool)
            .await
            .unwrap();
    for name in [
        "slug",
        "display_name",
        "last_study_at",
        "study_in_flight",
        "created_at",
    ] {
        assert!(columns.iter().any(|c| c.0 == name), "{name} is missing");
    }
    assert!(columns.iter().any(|c| c.0 == "slug" && c.1 == 1));

    let nullable: i64 = sqlx::query_scalar(
        "SELECT \"notnull\" FROM pragma_table_info('agents') WHERE name = 'area'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(nullable, 0);

    let sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE name = 'knowledge' AND type = 'table'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let squeezed: String = sql
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    assert!(!squeezed.contains("check(scope_kind"), "{sql}");
}

/// F2 acceptance: 30 permanent give exactly the 8 strongest, an index of 22 and at most 3 trial
/// lines, and the run records what was shown.
#[tokio::test]
async fn thirty_permanent_give_the_eight_strongest_an_index_of_22_and_three_trial_lines() {
    let pool = pool().await;
    let at = "2026-11-30T00:00:00+00:00";
    let mut strongest = Vec::new();
    for i in 1..=30 {
        let id = seed_area_row(&pool, "coding", &format!("p{i:02}"), "short", false, at).await;
        // The strongest are the LAST eight inserted, so neither id nor insert order explains it.
        let gain = if i > 22 { 0.9 } else { 0.5 };
        exam(&pool, id, gain, 0.4).await;
        if i > 22 {
            strongest.push(id);
        }
    }
    let mut trial = Vec::new();
    for day in 1..=5 {
        let at = format!("2026-11-0{day}T00:00:00+00:00");
        trial.push(seed_area_row(&pool, "coding", &format!("t{day}"), "new", true, &at).await);
    }

    let block = build_block_with(&pool, "coding", "x", true).await.unwrap();

    assert_eq!(&block.shown_ids[..AREA_TOP_N], &strongest[..]);
    assert_eq!(&block.shown_ids[AREA_TOP_N..], &trial[..AREA_TRIAL_LINES]);
    assert!(permanent_part(&block.text).chars().count() <= AREA_TOP_CHARS);
    let index = block.text.split("(titles only):").nth(1).unwrap();
    assert_eq!(index.matches("\n- p").count(), 22);

    let run_id = sqlx::query(
        "INSERT INTO runs (prompt, status, mode, created_at) VALUES ('p', 'running', 'worktree', 't')",
    )
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_rowid();
    record_shown(&pool, run_id, &block.shown_ids).await.unwrap();
    let mut got: Vec<i64> =
        sqlx::query_scalar("SELECT knowledge_id FROM run_knowledge WHERE run_id = ? AND shown = 1")
            .bind(run_id)
            .fetch_all(&pool)
            .await
            .unwrap();
    got.sort_unstable();
    let mut want = block.shown_ids.clone();
    want.sort_unstable();
    assert_eq!(got, want);
}

/// F1: the registry's columns, and no CHECK that would refuse the `area` scope of `knowledge`.
#[tokio::test]
async fn the_areas_table_has_its_columns_and_knowledge_scope_kind_has_no_check() {
    let pool = pool().await;
    let columns: Vec<(String, i64)> =
        sqlx::query_as("SELECT name, pk FROM pragma_table_info('areas')")
            .fetch_all(&pool)
            .await
            .unwrap();
    for name in [
        "slug",
        "display_name",
        "last_study_at",
        "study_in_flight",
        "created_at",
    ] {
        assert!(columns.iter().any(|c| c.0 == name), "{name} is missing");
    }
    assert!(columns.iter().any(|c| c.0 == "slug" && c.1 == 1));

    let nullable: i64 = sqlx::query_scalar(
        "SELECT \"notnull\" FROM pragma_table_info('agents') WHERE name = 'area'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(nullable, 0);

    let sql: String = sqlx::query_scalar(
        "SELECT sql FROM sqlite_master WHERE name = 'knowledge' AND type = 'table'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    let squeezed: String = sql
        .to_lowercase()
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    assert!(!squeezed.contains("check(scope_kind"), "{sql}");
}

#[tokio::test]
async fn permanent_rows_are_ordered_by_exam_gain_then_recency_not_green_rate() {
    let pool = pool().await;
    let a = seed_area_row(
        &pool,
        "coding",
        "a",
        "ba",
        false,
        "2026-11-01T00:00:00+00:00",
    )
    .await;
    let b = seed_area_row(
        &pool,
        "coding",
        "b",
        "bb",
        false,
        "2026-11-02T00:00:00+00:00",
    )
    .await;
    let c = seed_area_row(
        &pool,
        "coding",
        "c",
        "bc",
        false,
        "2026-11-20T00:00:00+00:00",
    )
    .await;
    let d = seed_area_row(
        &pool,
        "coding",
        "d",
        "bd",
        false,
        "2026-11-10T00:00:00+00:00",
    )
    .await;
    exam(&pool, a, 0.8, 0.2).await;
    exam(&pool, b, 0.6, 0.4).await;
    sqlx::query("UPDATE knowledge SET green_count = 10, outcome_count = 10 WHERE id = ?")
        .bind(b)
        .execute(&pool)
        .await
        .unwrap();
    let block = build_block(&pool, "coding", "x").await.unwrap();
    assert_eq!(block.shown_ids, vec![a, b, c, d]);
}

#[tokio::test]
async fn trial_lines_are_at_most_three_on_their_own_cap_and_marked() {
    let pool = pool().await;
    for i in 1..=8 {
        seed_area_row(
            &pool,
            "coding",
            &format!("p{i:02}"),
            "short",
            false,
            "2026-11-30T00:00:00+00:00",
        )
        .await;
    }
    let mut trial = Vec::new();
    for day in 1..=5 {
        let at = format!("2026-11-0{day}T00:00:00+00:00");
        trial.push(
            seed_area_row(
                &pool,
                "coding",
                &format!("t{day}"),
                "on probation",
                true,
                &at,
            )
            .await,
        );
    }
    let block = build_block_with(&pool, "coding", "x", true).await.unwrap();
    assert_eq!(block.shown_ids.len(), AREA_TOP_N + AREA_TRIAL_LINES);
    assert_eq!(block.text.matches("(on trial) ").count(), 3);
    assert_eq!(&block.shown_ids[AREA_TOP_N..], &trial[..3]);
}

/// Seeds three permanent and two trial principles in `coding`.
async fn seed_permanent_and_trial(pool: &SqlitePool) -> (Vec<i64>, Vec<i64>) {
    let at = "2026-11-30T00:00:00+00:00";
    let mut permanent = Vec::new();
    for title in ["perm-a", "perm-b", "perm-c"] {
        permanent.push(seed_area_row(pool, "coding", title, "kept", false, at).await);
    }
    let mut trial = Vec::new();
    for title in ["trial-a", "trial-b"] {
        trial.push(seed_area_row(pool, "coding", title, "probation", true, at).await);
    }
    (permanent, trial)
}

#[tokio::test]
async fn trial_principles_reach_the_prompt_only_while_study_is_on() {
    let pool = pool().await;
    let (permanent, trial) = seed_permanent_and_trial(&pool).await;

    // The default (study off): permanents only.
    let off = build_block(&pool, "coding", "x").await.unwrap();
    assert_eq!(off.shown_ids.len(), permanent.len());
    assert!(permanent.iter().all(|id| off.shown_ids.contains(id)));
    assert!(!off.text.contains("(on trial) ") && !off.text.contains("trial-a"));

    // Study on, whatever the exam says: permanents first, then the trial lines.
    for exam in [false, true] {
        let _guard = super::settings::testing::scoped(true, exam);
        let on = build_block(&pool, "coding", "x").await.unwrap();
        let want = permanent.len() + trial.len();
        assert_eq!(on.shown_ids.len(), want, "exam={exam}");
        assert_eq!(&on.shown_ids[permanent.len()..], &trial[..]);
        assert_eq!(on.text.matches("(on trial) ").count(), trial.len());
    }

    // Exam on with study off is not effective: still permanents only.
    let _guard = super::settings::testing::scoped(false, true);
    let blocked = build_block(&pool, "coding", "x").await.unwrap();
    assert_eq!(blocked.shown_ids, off.shown_ids);
}

#[tokio::test]
async fn an_area_with_only_trial_principles_has_an_empty_block_while_study_is_off() {
    let pool = pool().await;
    let at = "2026-11-30T00:00:00+00:00";
    seed_area_row(&pool, "coding", "t", "probation", true, at).await;
    let block = build_block(&pool, "coding", "x").await.unwrap();
    assert!(block.text.is_empty() && block.shown_ids.is_empty());
}

#[test]
fn truncation_never_splits_a_codepoint() {
    let s = "日本語".repeat(200);
    let t = truncate_chars(&s, 280);
    assert!(t.chars().count() <= 280 && t.ends_with('…'));
    assert_eq!(truncate_chars("short", 280), "short");
}

#[tokio::test]
async fn shown_ids_are_recorded_as_run_knowledge_rows_exactly() {
    let pool = pool().await;
    for i in 1..=12 {
        seed_area_row(
            &pool,
            "coding",
            &format!("p{i:02}"),
            "short",
            false,
            "2026-11-30T00:00:00+00:00",
        )
        .await;
    }
    let run_id = sqlx::query(
        "INSERT INTO runs (prompt, status, mode, created_at) VALUES ('p', 'running', 'worktree', 't')",
    )
    .execute(&pool)
    .await
    .unwrap()
    .last_insert_rowid();
    let block = build_block(&pool, "coding", "x").await.unwrap();
    let n = record_shown(&pool, run_id, &block.shown_ids).await.unwrap();
    assert_eq!(n as usize, block.shown_ids.len());
    let mut got: Vec<i64> =
        sqlx::query_scalar("SELECT knowledge_id FROM run_knowledge WHERE run_id = ? AND shown = 1")
            .bind(run_id)
            .fetch_all(&pool)
            .await
            .unwrap();
    got.sort_unstable();
    let mut want = block.shown_ids.clone();
    want.sort_unstable();
    assert_eq!(got, want);
    assert_eq!(
        want.len(),
        AREA_TOP_N,
        "the index-only titles must have no row"
    );
}

#[tokio::test]
async fn a_failing_read_gives_the_empty_block_not_an_error() {
    let pool = pool().await;
    pool.close().await;
    let block = block_for_agent(&pool, "a", "task").await;
    assert!(block.text.is_empty() && block.shown_ids.is_empty());
}

#[tokio::test]
async fn no_area_or_an_unknown_one_gives_the_empty_block() {
    let pool = pool().await;
    seed_area_row(
        &pool,
        "coding",
        "p",
        "body",
        false,
        "2026-11-30T00:00:00+00:00",
    )
    .await;
    insert_agent(&pool, "none", "user").await;
    insert_agent(&pool, "ghost", "user").await;
    insert_agent(&pool, "empty", "user").await;
    sqlx::query("UPDATE agents SET area = 'ghost' WHERE id = 'ghost'")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE agents SET area = 'research' WHERE id = 'empty'")
        .execute(&pool)
        .await
        .unwrap();
    for id in ["none", "ghost", "empty", "missing"] {
        let block = block_for_agent(&pool, id, "t").await;
        assert!(block.text.is_empty() && block.shown_ids.is_empty(), "{id}");
    }
}

async fn insert_area_row(pool: &SqlitePool, slug: &str, title: &str, trial: i64) -> i64 {
    sqlx::query_scalar(
        "INSERT INTO knowledge
           (layer, scope_kind, scope_id, source, kind, title, body, status, trial, created_at)
         VALUES ('procedural', 'area', ?, 'owner', 'memory', ?, 'b', 'active', ?, '2026-11-30T00:00:00+00:00')
         RETURNING id",
    )
    .bind(slug)
    .bind(title)
    .bind(trial)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
async fn summaries_count_permanent_trial_and_agents_per_area() {
    let pool = pool().await;
    insert_area_row(&pool, "coding", "p1", 0).await;
    insert_area_row(&pool, "coding", "p2", 0).await;
    insert_area_row(&pool, "coding", "t1", 1).await;
    for id in ["a1", "a2", "a3"] {
        insert_agent(&pool, id, "user").await;
        set_agent_area(&pool, id, Some("coding")).await.unwrap();
    }
    let all = views::summaries(&pool).await.unwrap();
    let slugs: Vec<&str> = all.iter().map(|s| s.slug.as_str()).collect();
    let mut sorted = slugs.clone();
    sorted.sort();
    assert_eq!(slugs, sorted);
    let coding = all.iter().find(|s| s.slug == "coding").unwrap();
    assert_eq!((coding.permanent, coding.trial, coding.agents), (2, 1, 3));
    let review = all.iter().find(|s| s.slug == "review").unwrap();
    assert_eq!((review.permanent, review.trial, review.agents), (0, 0, 0));
    assert!(!review.study_in_flight && review.last_study_at.is_none());
}

#[tokio::test]
async fn detail_lists_permanent_before_trial_and_null_exam_for_permanent() {
    let pool = pool().await;
    let trial = insert_area_row(&pool, "coding", "t1", 1).await;
    let perm = insert_area_row(&pool, "coding", "p1", 0).await;
    let d = views::detail(&pool, "coding").await.unwrap().unwrap();
    let ids: Vec<i64> = d.rows.iter().map(|r| r.id).collect();
    assert_eq!(ids, [perm, trial]);
    assert!(d.rows[0].exam.is_none());
    let exam = d.rows[1].exam.as_ref().unwrap();
    assert_eq!((exam.rounds, exam.gain), (0, None));
    assert!(views::detail(&pool, "nope").await.unwrap().is_none());
}

#[tokio::test]
async fn exam_gain_is_mean_with_minus_mean_without_of_the_newest_round() {
    let pool = pool().await;
    let id = insert_area_row(&pool, "coding", "t1", 1).await;
    // Two tasks per round: the valid-result unique index allows one row per (task, condition).
    for (round, task, condition, score) in [
        (1, 1, "with", 0.5),
        (1, 2, "with", 0.5),
        (1, 1, "without", 0.5),
        (1, 2, "without", 0.5),
        (2, 1, "with", 1.0),
        (2, 2, "with", 0.8),
        (2, 1, "without", 0.4),
        (2, 2, "without", 0.2),
    ] {
        sqlx::query(
            "INSERT INTO area_exam_results (knowledge_id, task_id, round, condition, score, created_at, protocol_version, subject_agent_id, principle_knowledge_id, runner, model, prompt_hash, principle_hash, pair_seq, pair_order, arm_pos, seed, context_hash)
             VALUES (?, ?, ?, ?, ?, 't', ?, 'subject', 1, 'runner', 'model', 'prompt', ?, ?, 'with_first', ?, 0, 'ctx')",
        )
        .bind(id)
        .bind(task)
        .bind(round)
        .bind(condition)
        .bind(score)
        .bind(exam::EXAM_PROTOCOL_VERSION)
        .bind(if condition == "with" { Some("hash") } else { None::<&str> })
        .bind((round - 1) * 5 + task)
        .bind(if condition == "with" { 1_i64 } else { 2 })
        .execute(&pool)
        .await
        .unwrap();
    }
    let d = views::detail(&pool, "coding").await.unwrap().unwrap();
    let exam = d.rows[0].exam.as_ref().unwrap();
    assert_eq!(exam.rounds, 2);
    assert!((exam.gain.unwrap() - 0.6).abs() < 1e-9, "{:?}", exam.gain);
}
