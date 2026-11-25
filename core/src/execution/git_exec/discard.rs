//! `Op::Discard`: throw a branch and/or a worktree away, after saving it under
//! `refs/nucleos/discarded/` so nothing is lost for good (spec 2026-11-24-vcs-discard-design §4–§5).

use super::*;
use crate::execution::vcs::{Branch, ClaimedRequest, TERMINAL_STATUSES};
use crate::execution::worktree::{self, WorktreeRow, paths_equal};
use sqlx::SqlitePool;
use std::path::PathBuf;

/// One entry of `git worktree list --porcelain`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    path: PathBuf,
    /// The short branch name; `None` for a detached HEAD.
    branch: Option<String>,
}

fn parse_worktree_list(text: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut current: Option<Entry> = None;
    for line in text.lines() {
        if let Some(path) = line.strip_prefix("worktree ") {
            if let Some(done) = current.take() {
                entries.push(done);
            }
            current = Some(Entry {
                path: PathBuf::from(path),
                branch: None,
            });
        } else if let (Some(branch), Some(entry)) = (line.strip_prefix("branch "), current.as_mut())
        {
            entry.branch = Some(
                branch
                    .strip_prefix("refs/heads/")
                    .unwrap_or(branch)
                    .to_owned(),
            );
        }
    }
    entries.extend(current);
    entries
}

fn safe_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// Whether any string value inside a stored request's args equals `branch`.
fn names_branch(value: &serde_json::Value, branch: &str) -> bool {
    match value {
        serde_json::Value::String(text) => text == branch,
        serde_json::Value::Array(items) => items.iter().any(|item| names_branch(item, branch)),
        serde_json::Value::Object(map) => map.values().any(|item| names_branch(item, branch)),
        _ => false,
    }
}

async fn feed_line(pool: Option<&SqlitePool>, request: &ClaimedRequest, kind: &str, text: &str) {
    if let Some(pool) = pool {
        let _ = crate::feed::append(
            pool,
            Some(request.project_id.as_str()),
            kind,
            text,
            request.run_id,
            Some(&crate::feed::Subject::Vcs(request.id)),
        )
        .await;
    }
}

/// A refusal: nothing was touched. Also a feed line, so the owner sees why.
async fn refuse(pool: Option<&SqlitePool>, request: &ClaimedRequest, reason: String) -> Outcome {
    feed_line(
        pool,
        request,
        "vcs_discard_refused",
        &format!("discard refused: {reason}"),
    )
    .await;
    Outcome::Failed {
        reason: format!("discard refused: {reason}"),
        exit_code: None,
        output_tail: String::new(),
    }
}

fn failed_text(reason: String) -> Outcome {
    Outcome::Failed {
        reason,
        exit_code: None,
        output_tail: String::new(),
    }
}

/// The `Succeeded` outcome: `output_tail` is the JSON the HTTP and MCP layers hand back.
fn done(
    status: &str,
    reference: Option<&str>,
    oid: Option<&str>,
    ahead: u64,
    name: &str,
) -> Outcome {
    let recover = reference.map(|reference| {
        format!(
            "git branch {name} {reference}   (or: git worktree add <path> -b {name} {reference})"
        )
    });
    Outcome::Succeeded {
        sha: oid.map(str::to_owned),
        output_tail: serde_json::json!({
            "status": status,
            "ref": reference,
            "oid": oid,
            "ahead": ahead,
            "recover": recover,
        })
        .to_string(),
    }
}

pub(super) async fn discard(
    pool: Option<&SqlitePool>,
    request: &ClaimedRequest,
    project_root: &Path,
    branch: Option<&Branch>,
    worktree_path: Option<&Path>,
    deadline: std::time::Instant,
) -> Outcome {
    if branch.is_none() && worktree_path.is_none() {
        return refuse(
            pool,
            request,
            "name a branch, a worktree, or both".to_owned(),
        )
        .await;
    }
    // Without the database the live owners cannot be checked, and a discard deletes work.
    let Some(pool) = pool else {
        return refuse(
            None,
            request,
            "no database to check the worktree's owner against".to_owned(),
        )
        .await;
    };
    let pool_opt = Some(pool);

    let listed = match git(project_root, &["worktree", "list", "--porcelain"], deadline).await {
        Ok(result) if result.succeeded() => result,
        Ok(result) => return failed("git worktree list failed".to_owned(), &result),
        Err(outcome) => return outcome,
    };
    let entries = parse_worktree_list(&listed.stdout);
    let Some(main) = entries.first() else {
        return failed_text("git listed no worktrees".to_owned());
    };

    // The worktree, if one was named.
    let mut target: Option<&Entry> = None;
    let mut worktree_gone = false;
    if let Some(path) = worktree_path {
        if paths_equal(&main.path, path) {
            return refuse(
                pool_opt,
                request,
                "that is the main checkout, not a worktree".to_owned(),
            )
            .await;
        }
        match entries.iter().find(|entry| paths_equal(&entry.path, path)) {
            Some(entry) => target = Some(entry),
            None if path.exists() => {
                return refuse(
                    pool_opt,
                    request,
                    format!(
                        "{} is not a registered worktree of this repository",
                        path.display()
                    ),
                )
                .await;
            }
            None => worktree_gone = true,
        }
    }

    // The branch that is actually being discarded.
    let name: String = match (branch, target.and_then(|entry| entry.branch.as_deref())) {
        (Some(branch), Some(held)) if branch.as_str() != held => {
            return refuse(
                pool_opt,
                request,
                format!(
                    "the worktree has `{held}` checked out, not `{}`",
                    branch.as_str()
                ),
            )
            .await;
        }
        (Some(branch), _) => branch.as_str().to_owned(),
        (None, Some(held)) => held.to_owned(),
        (None, None) => String::new(),
    };

    if !name.is_empty() {
        let release = crate::project::policy::release_branch_of(&request.project_id);
        let integration = request.integration_branch.as_ref().map(Branch::as_str);
        if matches!(name.as_str(), "master" | "main")
            || integration == Some(name.as_str())
            || crate::project::policy::is_release_branch(release.as_deref(), &name)
        {
            return refuse(
                pool_opt,
                request,
                format!("`{name}` is a protected branch (default, integration or release)"),
            )
            .await;
        }
        if main.branch.as_deref() == Some(name.as_str()) {
            return refuse(
                pool_opt,
                request,
                format!("`{name}` is checked out in the main checkout"),
            )
            .await;
        }
        if let Some(holder) = entries.iter().find(|entry| {
            entry.branch.as_deref() == Some(name.as_str())
                && !target.is_some_and(|target| paths_equal(&target.path, &entry.path))
        }) {
            return refuse(
                pool_opt,
                request,
                format!(
                    "`{name}` is checked out in the worktree {}",
                    holder.path.display()
                ),
            )
            .await;
        }
    }

    // Live owners: a worktree row whose owner has not ended keeps both its tree and its branch.
    let live: Vec<WorktreeRow> = match sqlx::query_as(
        "SELECT owner_kind, owner_id, project_id, project_root, path, branch
         FROM worktrees WHERE removed_at IS NULL AND project_id = ?",
    )
    .bind(&request.project_id)
    .fetch_all(pool)
    .await
    {
        Ok(rows) => rows,
        Err(error) => return failed_text(format!("could not read the worktree registry: {error}")),
    };
    let matched: Vec<&WorktreeRow> = live
        .iter()
        .filter(|row| {
            (!name.is_empty() && row.branch == name)
                || worktree_path.is_some_and(|path| paths_equal(Path::new(&row.path), path))
        })
        .collect();
    if !matched.is_empty() {
        // A negative retention makes every terminal owner a candidate, whatever its age.
        let terminal =
            match worktree::gc_candidates(pool, chrono::Utc::now(), chrono::Duration::days(-1))
                .await
            {
                Ok(rows) => rows,
                Err(error) => {
                    return failed_text(format!("could not read the worktree owners: {error}"));
                }
            };
        for row in &matched {
            let ended = terminal
                .iter()
                .any(|t| t.owner_kind == row.owner_kind && t.owner_id == row.owner_id);
            if !ended {
                return refuse(
                    pool_opt,
                    request,
                    format!(
                        "the {} {} still owns {} (`{}`)",
                        row.owner_kind, row.owner_id, row.path, row.branch
                    ),
                )
                .await;
            }
        }
    }

    // A pending request that names the branch would find it gone.
    if !name.is_empty() {
        let marks = TERMINAL_STATUSES
            .iter()
            .map(|_| "?")
            .collect::<Vec<_>>()
            .join(",");
        // Safe by construction: `marks` is only `?` placeholders; every value is bound.
        let sql = format!(
            "SELECT id, args FROM vcs_requests
             WHERE project_id = ? AND id != ? AND status NOT IN ({marks})"
        );
        let mut query = sqlx::query_as::<_, (i64, String)>(sqlx::AssertSqlSafe(sql))
            .bind(&request.project_id)
            .bind(request.id);
        for status in TERMINAL_STATUSES {
            query = query.bind(status);
        }
        match query.fetch_all(pool).await {
            Ok(rows) => {
                for (id, args) in rows {
                    let hit = serde_json::from_str::<serde_json::Value>(&args)
                        .map(|value| names_branch(&value, &name))
                        // Unreadable args: assume the worst.
                        .unwrap_or(true);
                    if hit {
                        return refuse(
                            pool_opt,
                            request,
                            format!("vcs request {id} is still pending on `{name}`"),
                        )
                        .await;
                    }
                }
            }
            Err(error) => {
                return failed_text(format!("could not read the pending requests: {error}"));
            }
        }
    }

    // The tip to save.
    let branch_ref = format!("refs/heads/{name}^{{commit}}");
    let branch_tip = if name.is_empty() {
        None
    } else {
        match git(
            project_root,
            &["rev-parse", "--verify", "--quiet", &branch_ref],
            deadline,
        )
        .await
        {
            Ok(result) if result.succeeded() && !result.stdout.trim().is_empty() => {
                Some(result.stdout.trim().to_owned())
            }
            Ok(_) => None,
            Err(outcome) => return outcome,
        }
    };
    let worktree_present = target.is_some();
    if branch_tip.is_none() && !worktree_present {
        // A second delivery of the same discard: already gone.
        return done("already_gone", None, None, 0, &name);
    }

    // Ahead of the integration branch (spec §4.3): a warning, not a refusal.
    let base = request
        .integration_branch
        .as_ref()
        .map(|branch| branch.as_str().to_owned())
        .unwrap_or_else(|| "master".to_owned());
    let tip_for_count = match (&branch_tip, target) {
        (Some(tip), _) => Some(tip.clone()),
        (None, Some(entry)) => match revision(&entry.path, "HEAD", deadline).await {
            Ok(sha) => Some(sha),
            Err(outcome) => return outcome,
        },
        (None, None) => None,
    };
    let mut ahead = 0_u64;
    if let Some(tip) = &tip_for_count {
        let range = format!("{base}..{tip}");
        if let Ok(result) = git(project_root, &["rev-list", "--count", &range], deadline).await
            && result.succeeded()
        {
            ahead = result.stdout.trim().parse().unwrap_or(0);
        }
    }

    // Save. A worktree is snapshotted whole (uncommitted work included); a bare branch is one ref.
    let label = if name.is_empty() {
        target
            .and_then(|entry| entry.path.file_name())
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_else(|| "worktree".to_owned())
    } else {
        name.clone()
    };
    let reference = match target {
        Some(entry) => {
            let message = format!("nucleos discard: {label}");
            match worktree::snapshot_worktree(&entry.path, &label, &message).await {
                Ok(reference) => reference,
                Err(error) => {
                    return failed_text(format!(
                        "nothing was discarded: the snapshot failed: {error}"
                    ));
                }
            }
        }
        None => {
            let tip = branch_tip.clone().unwrap_or_default();
            let seconds = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_secs())
                .unwrap_or(0);
            let base_ref = format!("refs/nucleos/discarded/{}-{seconds}", safe_name(&label));
            let mut reference = base_ref.clone();
            let mut attempt = 1_u32;
            loop {
                // The empty old value refuses to overwrite a ref that is already there.
                match git(
                    project_root,
                    &["update-ref", &reference, &tip, ""],
                    deadline,
                )
                .await
                {
                    Ok(result) if result.succeeded() => break,
                    Ok(_) => {}
                    Err(outcome) => return outcome,
                }
                attempt += 1;
                if attempt > 1000 {
                    return failed_text(format!("no free ref name under {base_ref}"));
                }
                reference = format!("{base_ref}-{attempt}");
            }
            reference
        }
    };
    let oid = match revision(project_root, &format!("{reference}^{{commit}}"), deadline).await {
        Ok(oid) => oid,
        Err(_) => {
            return failed_text(format!(
                "nothing was discarded: the snapshot ref {reference} does not resolve"
            ));
        }
    };

    // Delete. The ref exists now, so every failure from here on leaves the work recoverable.
    if let Some(entry) = target {
        if let Err(error) =
            worktree::remove_saved(project_root, &entry.path, worktree::GC_BACKOFF).await
        {
            return failed_text(format!(
                "saved as {reference} but the worktree could not be removed: {error}; the branch was kept"
            ));
        }
    } else if worktree_gone {
        let _ = git(project_root, &["worktree", "prune"], deadline).await;
    }
    if branch_tip.is_some() {
        match git(
            project_root,
            &["branch", "-D", "--end-of-options", &name],
            deadline,
        )
        .await
        {
            Ok(result) if result.succeeded() => {}
            Ok(result) => {
                return failed(
                    format!("saved as {reference} but `git branch -D {name}` failed"),
                    &result,
                );
            }
            Err(outcome) => return outcome,
        }
    }

    // The registry: no SQL of ours, `mark_removed` already knows how.
    for row in matched {
        if let Some(owner) = row.owner() {
            if let Err(error) = worktree::mark_removed(pool, owner).await {
                tracing::warn!(%error, path = %row.path, "discard: could not mark the worktree removed");
            }
        }
    }

    tracing::info!(
        vcs_request_id = request.id,
        branch = %name,
        worktree = ?worktree_path,
        reference = %reference,
        oid = %oid,
        ahead,
        "vcs: discarded"
    );
    let what = match (name.is_empty(), worktree_present) {
        (false, true) => format!("branch `{name}` and its worktree"),
        (false, false) => format!("branch `{name}`"),
        (true, _) => format!("worktree {label}"),
    };
    feed_line(
        Some(pool),
        request,
        "vcs_discard",
        &format!("discarded {what}; saved as {reference} ({oid})"),
    )
    .await;
    if ahead > 0 {
        feed_line(
            Some(pool),
            request,
            "vcs_discard_ahead",
            &format!(
                "`{label}` was {ahead} commit(s) ahead of {base}; recover with `git branch {label} {reference}`"
            ),
        )
        .await;
    }
    done("discarded", Some(&reference), Some(&oid), ahead, &label)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_the_porcelain_listing() {
        let text = "worktree /r\nHEAD abc\nbranch refs/heads/master\n\nworktree /r/w\nHEAD def\ndetached\n\nworktree /r/x\nHEAD 123\nbranch refs/heads/feat/a\n";
        let entries = parse_worktree_list(text);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].branch.as_deref(), Some("master"));
        assert_eq!(entries[1].branch, None);
        assert_eq!(entries[2].branch.as_deref(), Some("feat/a"));
    }

    #[test]
    fn finds_a_branch_anywhere_in_stored_args() {
        let value =
            serde_json::json!({"op":"merge","source":"feat/a","nested":["x",{"k":"feat/b"}]});
        assert!(names_branch(&value, "feat/a"));
        assert!(names_branch(&value, "feat/b"));
        assert!(!names_branch(&value, "feat"));
    }

    #[test]
    fn ref_names_are_made_safe() {
        assert_eq!(safe_name("feat/a b"), "feat-a-b");
    }
}
