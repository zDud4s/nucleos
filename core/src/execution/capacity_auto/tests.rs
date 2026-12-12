use super::*;

#[derive(serde::Deserialize)]
struct Vectors {
    cases: Vec<Case>,
}

#[derive(serde::Deserialize)]
struct Case {
    name: String,
    params: Params,
    steps: Vec<(f64, Option<f64>)>,
    expect: Vec<i64>,
}

/// The decision function is the broker's (`scripts/heavy_cost.py` `auto_step`) by contract: both
/// suites read the same vectors, so neither side can drift alone.
#[test]
fn step_follows_the_shared_vectors() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/vectors/capacity_auto.json");
    let vectors: Vectors = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert!(!vectors.cases.is_empty());
    for case in vectors.cases {
        assert_eq!(case.steps.len(), case.expect.len(), "{}", case.name);
        let mut state: Option<State> = None;
        let mut got = Vec::new();
        for (t, f) in &case.steps {
            let next = step(state.as_ref(), &case.params, *t, *f);
            got.push(next.value);
            state = Some(next);
        }
        assert_eq!(got, case.expect, "{}", case.name);
    }
}

fn write_headroom(dir: &Path, body: &str) {
    std::fs::write(dir.join(HEADROOM_NAME), body).unwrap();
}

fn numbers(mode: &str, fixed: i64) -> Vec<(String, String, i64)> {
    vec![(SLOTS.to_owned(), mode.to_owned(), fixed)]
}

#[test]
fn a_fresh_snapshot_is_read() {
    let dir = tempfile::tempdir().unwrap();
    write_headroom(dir.path(), r#"{"v":1,"ts":1000.0,"f":0.8,"logical":16}"#);
    assert_eq!(
        read_snapshot(dir.path(), 1010.0, 16),
        Ok(Snapshot { ts: 1000.0, f: 0.8 })
    );
}

#[test]
fn every_unusable_snapshot_names_its_fallback() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(read_snapshot(dir.path(), 1000.0, 16), Err(Fallback::Absent));
    write_headroom(dir.path(), "{not json");
    assert_eq!(
        read_snapshot(dir.path(), 1000.0, 16),
        Err(Fallback::Corrupt)
    );
    write_headroom(dir.path(), r#"{"ts":"soon","f":0.8}"#);
    assert_eq!(
        read_snapshot(dir.path(), 1000.0, 16),
        Err(Fallback::Corrupt)
    );
    write_headroom(dir.path(), r#"{"ts":1000.0,"f":1.7}"#);
    assert_eq!(
        read_snapshot(dir.path(), 1000.0, 16),
        Err(Fallback::Corrupt)
    );
    write_headroom(dir.path(), r#"{"ts":1000.0,"f":0.8,"logical":16}"#);
    assert_eq!(read_snapshot(dir.path(), 1031.0, 16), Err(Fallback::Stale));
    assert_eq!(read_snapshot(dir.path(), 998.0, 16), Err(Fallback::Stale));
    assert_eq!(
        read_snapshot(dir.path(), 1000.0, 8),
        Err(Fallback::Divergent)
    );
}

/// Auto with a fake snapshot: slack held for a full interval raises the value one step, and the
/// effective value follows; the configured number stays the floor.
#[test]
fn auto_rises_on_a_fake_snapshot_with_slack() {
    let dir = tempfile::tempdir().unwrap();
    let mut live = Live::default();
    for t in [0.0, 10.0, 20.0, 30.0] {
        write_headroom(dir.path(), &format!(r#"{{"ts":{t},"f":0.9,"logical":16}}"#));
        let snapshot = read_snapshot(dir.path(), t, 16);
        live.advance(&numbers("auto", 3), snapshot, 7, t);
    }
    assert_eq!(live.effective(SLOTS, 3), 4);
    let readout = live.readout();
    assert_eq!(readout.numbers[0].value, 4);
    assert_eq!(readout.fallback, None);
    // A number the reader configured differently since the tick answers its own fixed value.
    assert_eq!(live.effective(SLOTS, 5), 5);
    // A key nobody advanced answers its fixed value.
    assert_eq!(live.effective(TOTAL, 2), 2);
}

#[test]
fn a_stale_snapshot_drops_auto_to_fixed() {
    let dir = tempfile::tempdir().unwrap();
    let mut live = Live::default();
    for t in [0.0, 30.0] {
        write_headroom(dir.path(), &format!(r#"{{"ts":{t},"f":0.9}}"#));
        live.advance(&numbers("auto", 3), read_snapshot(dir.path(), t, 16), 7, t);
    }
    assert_eq!(live.effective(SLOTS, 3), 4);
    // The broker stopped writing: 60 s later the same file is stale.
    live.advance(
        &numbers("auto", 3),
        read_snapshot(dir.path(), 90.0, 16),
        7,
        90.0,
    );
    assert_eq!(live.effective(SLOTS, 3), 3);
    assert_eq!(live.readout().fallback, Some(Fallback::Stale));
    assert_eq!(live.readout().numbers[0].reason, "fallback: snapshot stale");
}

#[test]
fn a_fixed_number_ignores_the_snapshot() {
    let mut live = Live::default();
    for t in [0.0, 30.0, 60.0] {
        live.advance(&numbers("fixed", 3), Ok(Snapshot { ts: t, f: 1.0 }), 7, t);
    }
    assert_eq!(live.effective(SLOTS, 3), 3);
    assert_eq!(live.readout().numbers[0].value, 3);
}

/// Migration 0395 adds only modes, every one `fixed`, so an existing install keeps its limits, and
/// the wave cap becomes a setting holding the old constant.
#[tokio::test]
async fn the_migration_defaults_every_number_to_fixed() {
    let pool = crate::testdb::fresh_pool().await;
    sqlx::query("UPDATE autopilot_global SET max_concurrent_slots = 2, max_concurrent_total = 5")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO autopilot_state (project_id, mode, max_concurrent_slots) VALUES ('p', 'off', 3)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let modes: (String, String, String, i64) = sqlx::query_as(
        "SELECT max_concurrent_slots_mode, max_concurrent_total_mode, max_wave_workers_mode,
                max_wave_workers FROM autopilot_global",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        modes,
        (
            "fixed".into(),
            "fixed".into(),
            "fixed".into(),
            crate::execution::wave::MAX_WORKERS
        )
    );
    let project_mode: String = sqlx::query_scalar(
        "SELECT max_concurrent_slots_mode FROM autopilot_state WHERE project_id = 'p'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(project_mode, "fixed");

    use crate::execution::concurrency::{house_limit, slots_limit};
    assert_eq!(slots_limit(&pool, "p").await.unwrap(), 3);
    assert_eq!(slots_limit(&pool, "other").await.unwrap(), 2);
    assert_eq!(house_limit(&pool).await.unwrap(), 5);
    assert_eq!(crate::execution::wave::max_workers(&pool).await, 4);

    let configured = configured(&pool).await;
    assert!(configured.iter().all(|(_, mode, _)| mode == "fixed"));
}

/// A number in `auto` the loop never advanced (just after a restart) answers its configured value.
#[tokio::test]
async fn auto_without_live_state_answers_the_fixed_value() {
    let pool = crate::testdb::fresh_pool().await;
    sqlx::query(
        "UPDATE autopilot_global SET max_wave_workers = 6, max_wave_workers_mode = 'auto',
                max_concurrent_total = 5, max_concurrent_total_mode = 'auto'",
    )
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(crate::execution::wave::max_workers(&pool).await, 6);
    assert_eq!(
        crate::execution::concurrency::house_limit(&pool)
            .await
            .unwrap(),
        5
    );
}

/// A fixed per-project override is listed too, so the shell can switch it back to auto.
#[tokio::test]
async fn a_fixed_project_override_is_in_the_configured_numbers() {
    let pool = crate::testdb::fresh_pool().await;
    sqlx::query(
        "INSERT INTO autopilot_state (project_id, mode, max_concurrent_slots) VALUES ('p', 'off', 3)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES ('none', 'off')")
        .execute(&pool)
        .await
        .unwrap();
    let configured = configured(&pool).await;
    assert!(configured.contains(&("slots:p".to_owned(), "fixed".to_owned(), 3)));
    assert!(configured.iter().all(|(key, _, _)| key != "slots:none"));
}

/// `set_mode` writes the column and the next readout shows it; both directions, a project key,
/// and the refusals that write nothing.
#[tokio::test]
async fn set_mode_writes_and_refreshes_the_readout() {
    let pool = crate::testdb::fresh_pool().await;
    sqlx::query(
        "INSERT INTO autopilot_state (project_id, mode, max_concurrent_slots) VALUES ('sm', 'off', 2)",
    )
    .execute(&pool)
    .await
    .unwrap();
    let mode_in_readout = |key: &str| {
        readout()
            .numbers
            .into_iter()
            .find(|n| n.key == key)
            .map(|n| n.mode)
    };

    set_mode(&pool, WAVE_WORKERS, "auto").await.unwrap();
    assert_eq!(mode_in_readout(WAVE_WORKERS).as_deref(), Some("auto"));
    set_mode(&pool, WAVE_WORKERS, "fixed").await.unwrap();
    assert_eq!(mode_in_readout(WAVE_WORKERS).as_deref(), Some("fixed"));

    let key = project_key("sm");
    set_mode(&pool, &key, "auto").await.unwrap();
    assert_eq!(mode_in_readout(&key).as_deref(), Some("auto"));
    set_mode(&pool, &key, "fixed").await.unwrap();
    assert_eq!(mode_in_readout(&key).as_deref(), Some("fixed"));

    assert!(matches!(
        set_mode(&pool, "nope", "auto").await,
        Err(SetModeError::UnknownKey)
    ));
    assert!(matches!(
        set_mode(&pool, "slots:", "auto").await,
        Err(SetModeError::UnknownKey)
    ));
    assert!(matches!(
        set_mode(&pool, SLOTS, "turbo").await,
        Err(SetModeError::BadMode)
    ));
    assert!(matches!(
        set_mode(&pool, "slots:ghost", "auto").await,
        Err(SetModeError::NoSuchProject)
    ));
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM autopilot_state")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(rows, 1);
}

#[test]
fn the_heavy_dir_follows_the_broker() {
    // Only the shape: the variable itself is process-wide and other tests may read it.
    let dir = heavy_state_dir();
    let overridden = std::env::var_os("NUCLEOS_HEAVY_DIR").is_some_and(|d| !d.is_empty());
    if let Some(dir) = dir.filter(|_| !overridden) {
        assert!(dir.ends_with(Path::new(".nucleos").join("heavy")));
    }
}
