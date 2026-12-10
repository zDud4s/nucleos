//! No automation may be enabled while the settings make its trigger impossible.
//!
//! Checked here, at the HTTP door (PUT and rollback of `automations` and `autopilot`), and never in
//! the store: the startup import and the load of an inconsistent document must not fail. What is
//! impossible is `crate::automations::preconditions`' answer. A document that cannot be read is not
//! judged. A write the store is going to refuse anyway (invalid body, stale version) is let through,
//! so it keeps the store's own 422 or 409.

use axum::http::StatusCode;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tokio::sync::{Mutex, MutexGuard};

use super::super::common::refusal_with_detail;
use super::{Refused, refused, stored_version};
use crate::automations::Automations;
use crate::automations::preconditions::{hits, project_hits};
use crate::config::AutopilotRules;
use crate::project::rules::read_from;
use crate::settings::{self as store, DocType, Document, Scope, Snapshot};

/// The two documents are versioned apart, so the check and the write happen under one lock: without
/// it, enabling a rule and removing its setting could both pass against the other's old value.
static WRITES: Mutex<()> = Mutex::const_new(());

fn guarded(scope: &Scope, name: &str) -> bool {
    scope.project_id().is_some() && (name == Automations::NAME || name == AutopilotRules::NAME)
}

/// Held by the caller until its write is done; `None` for a document this guard does not read.
pub(super) async fn lock(scope: &Scope, name: &str) -> Option<MutexGuard<'static, ()>> {
    match guarded(scope, name) {
        true => Some(WRITES.lock().await),
        false => None,
    }
}

/// The body as the store would keep it; `None` when the store would refuse it.
fn decoded<T: DeserializeOwned>(doc: &DocType, body: &Value) -> Option<T> {
    let prepared = (doc.prepare)(body).ok()?;
    serde_json::from_str(&prepared.canonical).ok()
}

/// Refuses writing `body` as `doc` when it would leave an enabled rule that cannot fire.
/// `version` is the one the client read.
pub(super) fn check_write(
    snapshot: &Snapshot,
    scope: &Scope,
    doc: &DocType,
    body: &Value,
    version: i64,
) -> Result<(), Refused> {
    let Some(project) = scope.project_id() else {
        return Ok(());
    };
    if !guarded(scope, doc.name)
        || stored_version(snapshot, scope, doc.name).unwrap_or(0) != version
    {
        return Ok(());
    }
    let problems: Vec<String> = if doc.name == Automations::NAME {
        let (Some(new), Ok(rules)) = (
            decoded::<Automations>(doc, body),
            read_from::<AutopilotRules>(snapshot, project),
        ) else {
            return Ok(());
        };
        hits(project, &new, &rules)
            .iter()
            .map(|hit| format!("{} ({}) {}", hit.automation, hit.trigger, hit.reason))
            .collect()
    } else {
        let (Some(new), Ok(old), Ok(automations)) = (
            decoded::<AutopilotRules>(doc, body),
            read_from::<AutopilotRules>(snapshot, project),
            read_from::<Automations>(snapshot, project),
        ) else {
            return Ok(());
        };
        // Only what this write breaks: a project already inconsistent can still save the rest.
        let before = hits(project, &automations, &old);
        hits(project, &automations, &new)
            .iter()
            .filter(|hit| before.iter().all(|old| old.automation != hit.automation))
            .map(|hit| {
                format!(
                    "{} ({}) {}: disable the rule first",
                    hit.automation, hit.trigger, hit.reason
                )
            })
            .collect()
    };
    if problems.is_empty() {
        return Ok(());
    }
    Err(refusal_with_detail(
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid",
        problems.join("; "),
    ))
}

/// [`check_write`] for a rollback: the body is that of `to_version`. A version that does not exist
/// is left to the store's 404.
pub(super) async fn check_rollback(
    pool: &sqlx::SqlitePool,
    scope: &Scope,
    doc: &DocType,
    to_version: i64,
    version: i64,
) -> Result<(), Refused> {
    if !guarded(scope, doc.name) {
        return Ok(());
    }
    let rows = store::history(pool, scope, doc.name)
        .await
        .map_err(refused)?;
    let target = rows
        .iter()
        .find(|row| row.version == to_version)
        .and_then(|row| serde_json::from_str::<Value>(&row.body_json).ok());
    match target {
        Some(body) => check_write(&store::global().snapshot(), scope, doc, &body, version),
        None => Ok(()),
    }
}

/// The `inert` field of a read of `automations`: every enabled rule that cannot fire now.
/// `None` for any other document.
pub(super) fn inert(snapshot: &Snapshot, scope: &Scope, name: &str) -> Option<Value> {
    let project = scope.project_id()?;
    if name != Automations::NAME {
        return None;
    }
    Some(
        project_hits(snapshot, project)
            .iter()
            .map(|hit| json!({ "rule": hit.automation, "reason": hit.reason }))
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use axum::http::StatusCode;
    use serde_json::{Value, json};

    use super::super::super::tests::{test_state, workflow_call};
    use crate::config::{AutopilotRules, GatePlace};
    use crate::project::rules::testing::Home;
    use crate::settings::{self as store, Scope};
    use crate::state::AppState;

    const AUTOMATIONS: &str = "/settings/project:p1/automations";
    const AUTOPILOT: &str = "/settings/project:p1/autopilot";

    async fn fixture() -> (Home, AppState) {
        let home = Home::new();
        let state = test_state().await;
        sqlx::query("INSERT INTO autopilot_state (project_id, mode) VALUES ('p1', 'active')")
            .execute(&state.pool)
            .await
            .unwrap();
        (home, state)
    }

    fn rules(enabled: bool) -> Value {
        json!({ "rules": [{
            "name": "push-when-green",
            "enabled": enabled,
            "on": { "event": "published_green" },
            "do": { "action": "push", "remote": "origin" },
        }] })
    }

    fn with_targets() -> AutopilotRules {
        AutopilotRules {
            gate_command: Some("git --version".to_owned()),
            gate_after_land: true,
            gate_targets: Some(BTreeMap::from([("core".to_owned(), GatePlace::Local)])),
            ..AutopilotRules::default()
        }
    }

    fn without_targets() -> AutopilotRules {
        AutopilotRules {
            gate_targets: None,
            ..with_targets()
        }
    }

    fn with_release_branch() -> AutopilotRules {
        AutopilotRules {
            release_branch: Some("release".to_owned()),
            ..without_targets()
        }
    }

    fn body(rules: &AutopilotRules) -> Value {
        serde_json::to_value(rules).unwrap()
    }

    async fn put(state: &AppState, uri: &str, body: Value, version: i64) -> (StatusCode, Value) {
        let request = json!({ "body": body, "version": version });
        workflow_call(state.clone(), "PUT", uri, Some(request)).await
    }

    async fn rollback(state: &AppState, uri: &str, to: i64, version: i64) -> (StatusCode, Value) {
        let uri = format!("{uri}/rollback/{to}");
        let request = json!({ "version": version });
        workflow_call(state.clone(), "POST", &uri, Some(request)).await
    }

    async fn get(state: &AppState, uri: &str) -> Value {
        let (status, answer) = workflow_call(state.clone(), "GET", uri, None).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        answer
    }

    /// Writes past the HTTP door, which is how an inconsistent pair can exist.
    async fn seed(state: &AppState, name: &str, body: Value, expected: i64) {
        store::put(
            &state.pool,
            &Scope::project("p1"),
            name,
            &body,
            "test",
            Some(expected),
        )
        .await
        .expect("seed the document");
    }

    fn assert_refused(status: StatusCode, answer: &Value, words: &[&str]) {
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{answer}");
        assert_eq!(answer["refusal"], "invalid", "{answer}");
        let detail = answer["detail"].as_str().expect("a detail");
        for word in words {
            assert!(detail.contains(word), "`{word}` is not in: {detail}");
        }
    }

    #[tokio::test]
    async fn enabling_a_rule_without_autopilot_settings_is_422_and_writes_nothing() {
        let (_home, state) = fixture().await;

        let (status, answer) = put(&state, AUTOMATIONS, rules(true), 0).await;

        assert_refused(
            status,
            &answer,
            &["push-when-green", "published_green", "gate_targets"],
        );
        assert_eq!(get(&state, AUTOMATIONS).await["version"], 0);
    }

    #[tokio::test]
    async fn a_disabled_rule_is_accepted_without_autopilot_settings() {
        let (_home, state) = fixture().await;

        let (status, answer) = put(&state, AUTOMATIONS, rules(false), 0).await;

        assert_eq!(status, StatusCode::OK, "{answer}");
    }

    #[tokio::test]
    async fn enabling_a_rule_with_gate_targets_or_a_release_branch_is_200() {
        for autopilot in [with_targets(), with_release_branch()] {
            let (_home, state) = fixture().await;
            seed(&state, "autopilot", body(&autopilot), 0).await;

            let (status, answer) = put(&state, AUTOMATIONS, rules(true), 0).await;

            assert_eq!(status, StatusCode::OK, "{answer}");
            assert_eq!(get(&state, AUTOMATIONS).await["inert"], json!([]));
        }
    }

    #[tokio::test]
    async fn an_autopilot_write_that_breaks_an_enabled_rule_is_422() {
        let gate_off = AutopilotRules {
            gate_after_land: false,
            ..with_targets()
        };
        for (stored, new, missing) in [
            (with_targets(), without_targets(), "gate_targets"),
            (with_targets(), gate_off, "gate_after_land"),
            (with_release_branch(), without_targets(), "gate_targets"),
        ] {
            let (_home, state) = fixture().await;
            seed(&state, "autopilot", body(&stored), 0).await;
            seed(&state, "automations", rules(true), 0).await;

            let (status, answer) = put(&state, AUTOPILOT, body(&new), 1).await;

            assert_refused(status, &answer, &["push-when-green", "disable", missing]);
            assert_eq!(get(&state, AUTOPILOT).await["version"], 1);
        }
    }

    #[tokio::test]
    async fn the_same_autopilot_write_is_200_once_the_rule_is_disabled() {
        let (_home, state) = fixture().await;
        seed(&state, "autopilot", body(&with_targets()), 0).await;
        seed(&state, "automations", rules(true), 0).await;

        let (status, answer) = put(&state, AUTOMATIONS, rules(false), 1).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let (status, answer) = put(&state, AUTOPILOT, body(&without_targets()), 1).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
    }

    #[tokio::test]
    async fn an_inconsistent_project_reports_inert_saves_other_settings_and_can_disable() {
        let (_home, state) = fixture().await;
        seed(&state, "autopilot", body(&without_targets()), 0).await;
        seed(&state, "automations", rules(true), 0).await;

        assert_eq!(
            get(&state, AUTOMATIONS).await["inert"],
            json!([{
                "rule": "push-when-green",
                "reason": "needs gate_targets in autopilot settings",
            }])
        );
        let unrelated = AutopilotRules {
            max_turns: Some(40),
            ..without_targets()
        };
        let (status, answer) = put(&state, AUTOPILOT, body(&unrelated), 1).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        let (status, answer) = put(&state, AUTOMATIONS, rules(false), 1).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!(get(&state, AUTOMATIONS).await["inert"], json!([]));
    }

    #[tokio::test]
    async fn only_the_automations_read_carries_inert() {
        let (_home, state) = fixture().await;

        assert_eq!(get(&state, AUTOMATIONS).await["inert"], json!([]));
        assert!(get(&state, AUTOPILOT).await.get("inert").is_none());
    }

    #[tokio::test]
    async fn an_invalid_body_and_a_stale_version_keep_their_own_refusals() {
        let (_home, state) = fixture().await;

        let (status, answer) = put(&state, AUTOMATIONS, json!({ "rulez": [] }), 0).await;
        assert_refused(status, &answer, &["rulez"]);
        let (status, answer) = put(&state, AUTOMATIONS, rules(true), 7).await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(answer["refusal"], "stale");
    }

    #[tokio::test]
    async fn rolling_automations_back_to_an_enabled_rule_that_cannot_fire_is_422() {
        let (_home, state) = fixture().await;
        seed(&state, "automations", rules(true), 0).await;
        seed(&state, "automations", rules(false), 1).await;

        let (status, answer) = rollback(&state, AUTOMATIONS, 1, 2).await;

        assert_refused(status, &answer, &["push-when-green", "gate_targets"]);
        assert_eq!(get(&state, AUTOMATIONS).await["version"], 2);
    }

    #[tokio::test]
    async fn rolling_autopilot_back_under_an_enabled_rule_is_422() {
        let (_home, state) = fixture().await;
        seed(&state, "autopilot", body(&without_targets()), 0).await;
        seed(&state, "autopilot", body(&with_targets()), 1).await;
        seed(&state, "automations", rules(true), 0).await;

        let (status, answer) = rollback(&state, AUTOPILOT, 1, 2).await;
        assert_refused(status, &answer, &["push-when-green", "disable"]);

        let (status, answer) = rollback(&state, AUTOPILOT, 1, 9).await;
        assert_eq!(status, StatusCode::CONFLICT, "{answer}");
        assert_eq!(get(&state, AUTOPILOT).await["version"], 2);
    }
}
