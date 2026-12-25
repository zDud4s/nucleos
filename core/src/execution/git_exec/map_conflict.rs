//! A merge whose only conflict is the test map is resolved here, in the integration worktree, when
//! both sides only added to it; every other case is left for the caller to abort and escalate. What
//! was decided, either way, is what [`record_map_audit`] writes to the feed.

use super::*;
use crate::tests_map_merge::{self as classifier, Entry, Verdict};

#[cfg(test)]
mod tests;

/// The test map, relative to the repository root.
const MAP_FILE: &str = "nucleos.tests.yaml";

/// The queue's mark on its audit lines and log events.
const ORIGIN: &str = "vcs_queue";

/// The commits of the merge: the merge base, the target (`ours`) and the source (`theirs`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MapShas {
    pub base: String,
    pub ours: String,
    pub theirs: String,
}

/// What became of a conflict in the test map alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MapAudit {
    /// Both sides only added: the union was committed as the merge.
    Resolved {
        shas: MapShas,
        from_ours: Vec<Entry>,
        from_theirs: Vec<Entry>,
        /// The groups and entries added per side, source first.
        summary: String,
    },
    /// The classifier or the verification of the additions asked for the owner.
    Refused { shas: MapShas, reasons: Vec<String> },
}

/// What [`resolve_map_conflict`] did with the conflicted index.
pub(super) enum MapResolution {
    /// The conflict is not the test map's alone: nothing was read or written.
    NotOurs,
    /// The merge commit is made.
    Resolved(MapAudit),
    /// Still conflicted. `note` goes on the escalation's output tail.
    Unresolved {
        audit: Option<MapAudit>,
        note: String,
    },
}

/// Whether the map is the one unmerged path, edited on both sides of a common base with one regular
/// file mode, and git reported no other kind of conflict (a rename or a delete names its own).
fn only_the_map(listing: &str, merge_stdout: &str) -> Option<[String; 3]> {
    let mut stages: [Option<(String, String)>; 3] = [None, None, None];
    for line in listing.lines() {
        let (entry, path) = line.split_once('\t')?;
        if path != MAP_FILE {
            return None;
        }
        let mut fields = entry.split_whitespace();
        let (mode, sha, stage) = (fields.next()?, fields.next()?, fields.next()?);
        let slot = stage.parse::<usize>().ok()?.checked_sub(1)?;
        *stages.get_mut(slot)? = Some((mode.to_owned(), sha.to_owned()));
    }
    let content = format!("CONFLICT (content): Merge conflict in {MAP_FILE}");
    if merge_stdout
        .lines()
        .any(|line| line.starts_with("CONFLICT") && line.trim_end() != content)
    {
        return None;
    }
    let [Some(base), Some(ours), Some(theirs)] = stages else {
        return None;
    };
    let regular = matches!(base.0.as_str(), "100644" | "100755");
    (regular && base.0 == ours.0 && base.0 == theirs.0).then_some([base.1, ours.1, theirs.1])
}

/// Resolves the conflict `merge` left in `integration`, if it is one this can resolve. Never aborts:
/// on anything but [`MapResolution::Resolved`] the merge is still in progress.
pub(super) async fn resolve_map_conflict(
    integration: &Path,
    listing: &str,
    merge: &CommandResult,
    source: &str,
    target: &str,
    deadline: std::time::Instant,
) -> MapResolution {
    let Some(blobs) = only_the_map(listing, &merge.stdout) else {
        return MapResolution::NotOurs;
    };
    match attempt(integration, &blobs, source, target, deadline).await {
        Ok(resolution) => resolution,
        Err(error) => {
            tracing::info!(origin = ORIGIN, source, target, %error, "test map not auto-resolved");
            MapResolution::Unresolved {
                audit: None,
                note: format!("\nthe test map was not auto-resolved: {error}\n"),
            }
        }
    }
}

async fn attempt(
    integration: &Path,
    blobs: &[String; 3],
    source: &str,
    target: &str,
    deadline: std::time::Instant,
) -> Result<MapResolution, String> {
    let mut texts = Vec::with_capacity(blobs.len());
    for sha in blobs {
        let text = blob(integration, sha, deadline)
            .await
            .ok_or_else(|| format!("could not read blob {sha}"))?;
        // A lossy read would be written back as different bytes.
        if text.contains('\u{FFFD}') {
            return Err(format!("{MAP_FILE} is not valid UTF-8"));
        }
        texts.push(text);
    }
    let ours = output_of(integration, &["rev-parse", "HEAD"], deadline).await?;
    let theirs = output_of(integration, &["rev-parse", "MERGE_HEAD"], deadline).await?;
    let base = output_of(integration, &["merge-base", &ours, &theirs], deadline).await?;
    let shas = MapShas { base, ours, theirs };

    let verdict = classifier::classify(&texts[0], &texts[1], &texts[2]);
    let refused = match &verdict {
        Verdict::NeedsOwner { reasons } => Some(reasons.clone()),
        Verdict::AdditionOnly { .. } => classifier::verify_additions(&verdict, integration).err(),
    };
    if let Some(reasons) = refused {
        let lines: Vec<String> = reasons
            .iter()
            .map(|reason| format!("{}: {}", reason.kind.as_str(), reason.line()))
            .collect();
        tracing::info!(
            origin = ORIGIN,
            source,
            target,
            base = %shas.base,
            ours = %shas.ours,
            theirs = %shas.theirs,
            reasons = ?lines,
            "test map conflict needs the owner"
        );
        return Ok(MapResolution::Unresolved {
            note: format!(
                "\nthe test map needs the owner:\n{}\n",
                classifier::owner_diff(&reasons)
            ),
            audit: Some(MapAudit::Refused {
                shas,
                reasons: lines,
            }),
        });
    }
    let summary = verdict.audit_summary(target, source);
    let Verdict::AdditionOnly {
        merged,
        from_ours,
        from_theirs,
        ..
    } = verdict
    else {
        return Err("the classifier gave no merged map".to_owned());
    };
    let summary = summary.unwrap_or_else(|| "auto-resolved".to_owned());

    tokio::fs::write(integration.join(MAP_FILE), merged)
        .await
        .map_err(|error| format!("could not write {MAP_FILE}: {error}"))?;
    output_of(integration, &["add", "--", MAP_FILE], deadline).await?;
    let message = format!("chore: merge {source} into {target}");
    let mut commit = NEUTRAL_MERGE_CONFIG.to_vec();
    commit.extend(["commit", "--no-verify", "-m", &message]);
    output_of(integration, &commit, deadline).await?;

    tracing::info!(
        origin = ORIGIN,
        source,
        target,
        base = %shas.base,
        ours = %shas.ours,
        theirs = %shas.theirs,
        %summary,
        "test map conflict auto-resolved"
    );
    Ok(MapResolution::Resolved(MapAudit::Resolved {
        shas,
        from_ours,
        from_theirs,
        summary,
    }))
}

/// The trimmed stdout of a git command that must succeed.
async fn output_of(
    repo: &Path,
    args: &[&str],
    deadline: std::time::Instant,
) -> Result<String, String> {
    match git(repo, args, deadline).await {
        Ok(done) if done.succeeded() => Ok(done.stdout.trim().to_owned()),
        Ok(done) => Err(done.output_tail.trim().to_owned()),
        Err(_) => Err("git did not run to completion".to_owned()),
    }
}

fn labels(entries: &[Entry]) -> String {
    let labels: Vec<&str> = entries.iter().map(|entry| entry.label.as_str()).collect();
    format!("[{}]", labels.join(", "))
}

/// The feed line of an [`MapAudit`]: an `action_authorized` for a resolution, and for a refusal
/// (nothing was authorized) a `vcs_resolution_skipped` carrying the reasons.
pub(super) async fn record_map_audit(
    pool: &sqlx::SqlitePool,
    request: &crate::execution::vcs::ClaimedRequest,
    source: &str,
    target: &str,
    audit: &MapAudit,
) {
    let commits = |shas: &MapShas| {
        format!(
            "origin {ORIGIN}, request {}, merging {source} into {target}, base {}, ours {}, theirs {}",
            request.id, shas.base, shas.ours, shas.theirs
        )
    };
    let project = Some(request.project_id.as_str());
    let subject = crate::feed::Subject::Vcs(request.id);
    // One call per kind: the shell's state-map check reads each kind off the call that writes it.
    let written = match audit {
        MapAudit::Resolved {
            shas,
            from_ours,
            from_theirs,
            summary,
        } => {
            let line = format!(
                "{MAP_FILE} {summary} ({}; from_ours {}; from_theirs {})",
                commits(shas),
                labels(from_ours),
                labels(from_theirs)
            );
            crate::feed::append(
                pool,
                project,
                "action_authorized",
                &line,
                request.run_id,
                Some(&subject),
            )
            .await
        }
        MapAudit::Refused { shas, reasons } => {
            let line = format!(
                "{MAP_FILE} not auto-resolved ({}): {}",
                commits(shas),
                reasons.join("; ")
            );
            crate::feed::append(
                pool,
                project,
                "vcs_resolution_skipped",
                &line,
                request.run_id,
                Some(&subject),
            )
            .await
        }
    };
    if let Err(error) = written {
        tracing::warn!(vcs_request_id = request.id, %error, "test map audit line not recorded");
    }
}
