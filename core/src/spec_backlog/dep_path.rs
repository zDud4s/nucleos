//! A dependency named by another spelling of a known spec's path: the basename match that criteria
//! validation uses, and the triage rule `dep_path_form` that closes the questions raised before it.

use std::sync::LazyLock;

use regex::Regex;
use sqlx::SqlitePool;

use super::model::{DepSource, spec_id as spec_id_of};
use super::store::{self, StoreError};
use super::triage_rules::{Reason, RunReport, close_question};

/// Directory prefixes a spec path may be spelled with; `.ai/specs/` is retired.
const PREFIXES: [&str; 3] = [".ai/specs/", "specs/", "<state_dir>/specs/"];

/// The stored path among `known` that `declared` names: the exact path, or else the one whose
/// basename equals `declared` once separators are normalised and one known prefix is stripped.
/// `None` when nothing matches, and also when more than one known spec has that basename.
pub(super) fn match_known<'a>(declared: &str, known: &'a [String]) -> Option<&'a String> {
    if let Some(exact) = known.iter().find(|path| *path == declared) {
        return Some(exact);
    }
    let normalised = declared.trim().replace('\\', "/");
    let name = PREFIXES
        .iter()
        .find_map(|prefix| normalised.strip_prefix(prefix))
        .unwrap_or(&normalised);
    let mut matches = known.iter().filter(|path| basename(path) == name);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

fn basename(path: &str) -> &str {
    path.rsplit(['/', '\\']).next().unwrap_or(path)
}

/// The path an "unknown dependency" question names, or `None` for any other question.
fn asked_path(question: &str) -> Option<&str> {
    static ASKED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^depends on `([^`]+)`, which is not a known spec: does it exist, or is the path wrong\?$",
        )
        .expect("valid dependency question pattern")
    });
    ASKED
        .captures(question.trim())
        .and_then(|found| found.get(1))
        .map(|path| path.as_str())
}

/// Closes the open questions whose dependency is a spec of the asking spec's project, and records
/// the dependency (never of a spec on itself). A row the owner reopened is left alone.
pub(super) async fn close_resolved(
    pool: &SqlitePool,
    report: &mut RunReport,
) -> Result<(), StoreError> {
    let rows: Vec<(String, String, Option<String>, String)> = sqlx::query_as(
        "SELECT q.id, q.spec_id, s.project_id, q.question \
         FROM spec_questions q JOIN specs s ON s.id = q.spec_id \
         WHERE q.status = 'open' AND q.reopened_at IS NULL ORDER BY q.created_at, q.id",
    )
    .fetch_all(pool)
    .await?;
    for (id, asking, project_id, question) in rows {
        let Some(declared) = asked_path(&question) else {
            continue;
        };
        let known = store::list_paths_by_project(pool, project_id.as_deref()).await?;
        let Some(path) = match_known(declared, &known) else {
            continue;
        };
        let target = spec_id_of(project_id.as_deref(), path);
        if target != asking {
            store::add_dep(pool, &asking, &target, DepSource::Extracted).await?;
        }
        if close_question(pool, &report.run_id, &id, Reason::DependencyResolved, None).await? {
            report.closed(Reason::DependencyResolved);
        }
    }
    Ok(())
}
