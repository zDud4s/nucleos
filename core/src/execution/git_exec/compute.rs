//! Computing a merge or a revert in the integration worktree, and the line-ending note that explains a conflict.

use super::*;

/// The prefix of the daemon's own worktree directory inside a project's worktree root.
///
/// The worktree orphan sweeper claims only `run-<id>` and `job-<id>`, so this name is invisible to it.
pub const INTEGRATION_PREFIX: &str = "integration-";

/// Where this project's integration worktree lives.
///
/// Qualified by the project's directory name plus a hash of its whole path: `NUCLEOS_WORKTREE_ROOT`
/// is used verbatim and shared by every project, and an unqualified directory would be silently
/// shared, so a second project would compute inside the first one's worktree and object database.
pub fn integration_worktree(project_root: &Path) -> std::path::PathBuf {
    let project = project_root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "unnamed".to_owned());
    // FNV-1a over the whole path: stable across builds (unlike `DefaultHasher`), so the directory
    // found after a restart is the one left before it.
    let hash = project_root
        .to_string_lossy()
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    crate::execution::worktree::worktree_root(project_root)
        .join(format!("{INTEGRATION_PREFIX}{project}-{:08x}", hash as u32))
}

/// A merge that exists as an object and has not been published.
#[derive(Debug)]
pub struct Computed {
    /// Where the target branch was when the merge was computed against it. The compare-and-swap
    /// value: publishing is only safe if the branch is still here.
    pub old: String,
    pub new: String,
    /// What the merge printed, for the row to record; `publish` moves it into the `Outcome`.
    pub output_tail: String,
}

/// What `pending_map_blob` holds when the merge deletes the test map: there is no blob to name,
/// and deleting the map is still a change the owner approves.
pub const DELETED_MAP: &str = "deleted";

/// Whether `computed` changes the test map, and if so the blob id the target would carry (or
/// `DELETED_MAP`). Diffs `old..new`, the merge commit against the target it would replace, so it
/// sees the map however it reached the source branch: an edit, a checkout from another ref, a
/// cherry-pick, a merge.
pub(super) async fn map_change(
    project_root: &Path,
    computed: &Computed,
    deadline: std::time::Instant,
) -> Result<Option<String>, Outcome> {
    let map = crate::tests_map::MAP_FILE;
    let changed = git(
        project_root,
        &[
            "diff",
            "--name-only",
            &computed.old,
            &computed.new,
            "--",
            map,
        ],
        deadline,
    )
    .await?;
    if changed.exit_code != Some(0) {
        return Err(Outcome::Failed {
            reason: format!("could not tell whether this merge changes {map}"),
            exit_code: changed.exit_code,
            output_tail: changed.output_tail,
        });
    }
    if changed.stdout.trim().is_empty() {
        return Ok(None);
    }
    let spec = format!("{}:{map}", computed.new);
    let blob = git(
        project_root,
        &["rev-parse", "--verify", "--quiet", &spec],
        deadline,
    )
    .await?;
    Ok(Some(if blob.exit_code == Some(0) {
        blob.stdout.trim().to_owned()
    } else {
        DELETED_MAP.to_owned()
    }))
}

/// Whether this merge publishes into the project's integration branch, the target the test map
/// governs. Unknown (the branch could not be resolved) counts as yes: the safe side of a guard
/// is the side that asks.
pub(super) fn lands_on_the_integration_branch(
    request: &crate::execution::vcs::ClaimedRequest,
    target: &crate::execution::vcs::Branch,
) -> bool {
    request
        .integration_branch
        .as_ref()
        .is_none_or(|branch| branch.as_str() == target.as_str())
}

/// Computes the revert of `merge_sha` on top of `target`, on a detached HEAD in the integration
/// worktree.
///
/// A landing is a single-parent commit and reverts as it is; an older `--no-ff` merge commit needs
/// `-m 1`, its first parent being the line it landed on. A commit not on `target` is refused before
/// anything is touched, and a conflicting revert is aborted and reported as `Failed`, never escalated (the
/// resolver only resolves merges).
pub async fn compute_revert(
    project_root: &Path,
    merge_sha: &str,
    target: &str,
    deadline: std::time::Instant,
) -> Result<Computed, Outcome> {
    let integration = prepare_integration_worktree(project_root, deadline).await?;

    let checkout = git(&integration, &["checkout", "--detach", target], deadline).await?;
    if !checkout.succeeded() {
        return Err(failed(
            format!("could not check out {target} to revert on"),
            &checkout,
        ));
    }

    let old = revision(&integration, "HEAD", deadline).await?;

    let on_target = git(
        &integration,
        &["merge-base", "--is-ancestor", merge_sha, "HEAD"],
        deadline,
    )
    .await?;
    if !on_target.succeeded() {
        return Err(failed(
            format!("{merge_sha} is not on {target}, nothing was reverted"),
            &on_target,
        ));
    }

    let listed = git(
        &integration,
        &["rev-list", "--parents", "-1", "--end-of-options", merge_sha],
        deadline,
    )
    .await?;
    // The commit itself, then one sha per parent.
    let mainline: &[&str] = if listed.stdout.split_whitespace().count() > 2 {
        &["-m", "1"]
    } else {
        &[]
    };
    let mut words = vec!["revert"];
    words.extend_from_slice(mainline);
    words.extend(["--no-edit", "--end-of-options", merge_sha]);
    let revert = git(&integration, &words, deadline).await?;
    if !revert.succeeded() {
        // Best-effort: the next operation resets this worktree anyway, and the abort must not
        // replace git's own refusal, which is what the row records.
        let _ = git(&integration, &["revert", "--abort"], deadline).await;
        return Err(failed(
            format!("reverting {merge_sha} on {target} failed, nothing was reverted"),
            &revert,
        ));
    }

    let new = revision(&integration, "HEAD", deadline).await?;
    Ok(Computed {
        old,
        new,
        output_tail: revert.output_tail,
    })
}

/// Computes `source` into `target` on a detached HEAD in the daemon's integration worktree.
///
/// `Err` is the outcome to record: a conflict is the answer to the question asked. `--no-ff` (but
/// for a child merge), so the merge commit's first parent is the old target and every publish is a
/// fast-forward (even merging `master` into an agent's own branch). A landing's merge commit is then
/// replaced by its squash (`squash.rs`).
///
/// `audit` says what became of a conflict in the test map alone; it is set on `Ok` and on `Err`
/// alike.
pub async fn compute_merge(
    project_root: &Path,
    source: &str,
    target: &str,
    deadline: std::time::Instant,
    audit: &mut Option<MapAudit>,
) -> Result<Computed, Outcome> {
    merge_into(project_root, source, source, target, deadline, audit).await
}

/// Config the owner's queue merge runs under: the LFS filter driver is neutral (an imported
/// commit's `.gitattributes` may name `filter=lfs`, and the merge must run no driver for it) and
/// no hook path is honoured. `core.fsmonitor=` comes from `worktree::git()`, which every git of
/// the owner goes through.
pub(super) const NEUTRAL_MERGE_CONFIG: [&str; 10] = [
    "-c",
    "filter.lfs.smudge=",
    "-c",
    "filter.lfs.clean=",
    "-c",
    "filter.lfs.process=",
    "-c",
    "filter.lfs.required=false",
    "-c",
    "core.hooksPath=",
];

/// The `git merge` words of the queue: neutral config first, then the `--no-ff` merge.
pub(super) fn merge_args(source: &str, target: &str, merge_ref: &str) -> Vec<String> {
    merge_args_with(source, target, merge_ref, false)
}

/// `merge_args`, or with `fast_forward` the `--ff-only` form (no message: no commit is made).
pub(super) fn merge_args_with(
    source: &str,
    target: &str,
    merge_ref: &str,
    fast_forward: bool,
) -> Vec<String> {
    let mut words: Vec<String> = NEUTRAL_MERGE_CONFIG
        .iter()
        .map(|w| (*w).to_owned())
        .collect();
    if fast_forward {
        words.extend(["merge", "--ff-only", merge_ref].map(str::to_owned));
    } else {
        words.extend(
            [
                "merge",
                "--no-ff",
                "-m",
                &format!("chore: merge {source} into {target}"),
                merge_ref,
            ]
            .map(str::to_owned),
        );
    }
    words
}

/// Whether this merge brings a child into its parent, where a fast-forward may replace the merge
/// commit: a tree leaf (`tree/<tree>/<leaf>`, a ticket leaf included) into a non-leaf branch that
/// is not the trunk. Either way the queue publishes it as one squash commit (`squash.rs`).
pub(super) fn child_merge_applies(source: &str, target: &str) -> bool {
    super::squash::is_leaf_branch(source)
        && !super::squash::is_leaf_branch(target)
        && !matches!(target, "master" | "main")
}

/// `compute_merge` of `merge_ref` (a branch or a sha) under the name `source`, which is the one the
/// merge message and the errors use.
pub async fn compute_merge_of(
    project_root: &Path,
    source: &str,
    merge_ref: &str,
    target: &str,
    deadline: std::time::Instant,
) -> Result<Computed, Outcome> {
    merge_into(project_root, source, merge_ref, target, deadline, &mut None).await
}

async fn merge_into(
    project_root: &Path,
    source: &str,
    merge_ref: &str,
    target: &str,
    deadline: std::time::Instant,
    audit: &mut Option<MapAudit>,
) -> Result<Computed, Outcome> {
    let integration = prepare_integration_worktree(project_root, deadline).await?;

    // Detach rather than checkout: `--detach` is permitted even when `target` is checked out in
    // another worktree, which is the ordinary case — the user is standing on it.
    let checkout = git(&integration, &["checkout", "--detach", target], deadline).await?;
    if !checkout.succeeded() {
        return Err(failed(
            format!("could not check out {target} to merge into"),
            &checkout,
        ));
    }

    let old = revision(&integration, "HEAD", deadline).await?;

    // The parent tip (HEAD, detached on `target`) being an ancestor of the child means a merge
    // commit would add nothing: advance with `--ff-only`. Anything else, or a check that cannot be
    // answered, keeps the `--no-ff` merge.
    let fast_forward = child_merge_applies(source, target)
        && git(
            &integration,
            &["merge-base", "--is-ancestor", "HEAD", merge_ref],
            deadline,
        )
        .await
        .is_ok_and(|checked| checked.succeeded());
    let merge_words = merge_args_with(source, target, merge_ref, fast_forward);
    let merge_words: Vec<&str> = merge_words.iter().map(String::as_str).collect();
    let merge = git(&integration, &merge_words, deadline).await?;
    // What the test map's resolver has to add to git's account.
    let mut map_note = String::new();
    if !merge.succeeded() {
        // The conflicted index is read BEFORE the abort, which destroys it: every question asked of
        // it (the test map, whether anything conflicted, line endings) comes first.
        let unmerged = match git(&integration, &["ls-files", "--unmerged"], deadline).await {
            Ok(listed) if listed.succeeded() => Some(listed.stdout),
            // Could not look: escalate and say only what git said.
            _ => None,
        };
        let resolution = match unmerged.as_deref() {
            Some(listing) => {
                resolve_map_conflict(&integration, listing, &merge, source, target, deadline).await
            }
            None => MapResolution::NotOurs,
        };
        let done = match resolution {
            MapResolution::Resolved(done) => done,
            other => {
                if let MapResolution::Unresolved {
                    audit: refused,
                    note,
                } = other
                {
                    *audit = refused;
                    map_note = note;
                }
                let listing = unmerged.as_deref();
                return Err(abort_conflict(
                    &integration,
                    listing,
                    &merge,
                    source,
                    target,
                    &map_note,
                    deadline,
                )
                .await);
            }
        };
        if let MapAudit::Resolved { summary, .. } = &done {
            map_note = format!("\n{summary}\n");
        }
        *audit = Some(done);
    }
    let output_tail = format!("{}{map_note}", merge.output_tail);

    let new = revision(&integration, "HEAD", deadline).await?;
    // Every queued merge is checked, resolution or not (#908): a clean-looking merge can still
    // carry a committed conflict block. Nothing is published yet, so refusing here is enough; the
    // worktree is also put back on the target so the commit is not left checked out.
    if new != old {
        let hits = markers_introduced(&integration, &old, &new, deadline).await?;
        if !hits.is_empty() {
            let _ = git(&integration, &["reset", "--hard", &old], deadline).await;
            return Err(Outcome::Escalated {
                reason: format!(
                    "merging {source} into {target} would put conflict markers in {}, so nothing \
                     was published. The branch carries a half-resolved conflict; it needs a person \
                     or a resolver to clean it before it can land.",
                    hits.join(", ")
                ),
                exit_code: merge.exit_code,
                output_tail,
            });
        }
    }
    Ok(Computed {
        old,
        new,
        output_tail,
    })
}

/// Aborts a merge that did not go through and says what it was: a conflict, or a merge git never
/// started.
async fn abort_conflict(
    integration: &Path,
    unmerged: Option<&str>,
    merge: &CommandResult,
    source: &str,
    target: &str,
    map_note: &str,
    deadline: std::time::Instant,
) -> Outcome {
    let note = match unmerged {
        Some(listing) => endings_note(integration, listing, source, target, deadline).await,
        None => String::new(),
    };
    // Best-effort: the next operation resets this worktree anyway, and a failure to abort must
    // not replace the conflict — the conflict is what the caller needs to read.
    let _ = git(integration, &["merge", "--abort"], deadline).await;

    // A merge that never started (e.g. a branch name that does not exist) is not a conflict:
    // `Escalated` promises a resolution agent, which would have nothing staged to resolve. Two
    // signals: an empty unmerged index, and no "CONFLICT" in git's output.
    if unmerged.is_some_and(|listing| listing.trim().is_empty())
        && !merge.output_tail.contains("CONFLICT")
    {
        return Outcome::Failed {
            reason: format!(
                "merging {source} into {target} did not happen at all: git refused the merge \
                 before starting it, and nothing anywhere is left conflicted. It is the \
                 request that is wrong rather than the branches — most often a name no branch \
                 has — and what git printed says which."
            ),
            exit_code: merge.exit_code,
            output_tail: merge.output_tail.clone(),
        };
    }

    // The reason names the queue as the owner: the merge ran in an integration worktree the asker
    // does not have, and merging the other direction meets the same conflict.
    Outcome::Escalated {
        reason: format!(
            "merging {source} into {target} conflicts, so nothing was published and no copy \
             was left conflicted. This is the queue's to carry and not yours to fix from \
             here — the merge ran in an integration worktree you do not have, and there is no \
             conflicted state in your copy to resolve. What happens next is not yours to start \
             either: a resolution starts as soon as the project has a free slot, in a \
             worktree of its own with the conflict already staged, and if one cannot be started \
             then this row is what asks a person to look. Do not re-run the merge, and do not \
             merge the \
             other direction to get at the conflict — it is the same conflict, and it is \
             computed here too."
        ),
        exit_code: merge.exit_code,
        // The notes ride with git's own output: `resolver.rs` hands the tail to the resolution
        // agent as "git's own account of the conflict".
        output_tail: format!("{}{note}{map_note}", merge.output_tail),
    }
}

/// What a conflict's two sides do about line endings, when they do not do the same thing.
///
/// Sides that disagree about endings make a three-way merge conflict from the first line to the last
/// whatever the real change was, and the markers then say nothing; the queue holds both blobs at the
/// moment it gives up. Silent unless the sides differ, and silent for binary files (all CRLF against
/// all LF is the only pure signal). `None` from a read means nothing to say, not an error.
pub(super) async fn endings_note(
    repo: &Path,
    unmerged: &str,
    source: &str,
    target: &str,
    deadline: std::time::Instant,
) -> String {
    let mut said = Vec::new();
    for (path, ours, theirs) in sides(unmerged).into_iter().take(INSPECTED_PATHS) {
        // A path with only one side is a delete/modify conflict: there is no second set of endings
        // to disagree with.
        let (Some(ours), Some(theirs)) = (ours, theirs) else {
            continue;
        };
        let (Some(ours), Some(theirs)) = (
            blob(repo, &ours, deadline).await,
            blob(repo, &theirs, deadline).await,
        ) else {
            continue;
        };
        let (mine, yours) = (Endings::of(&ours), Endings::of(&theirs));
        if mine == yours || mine == Endings::Absent || yours == Endings::Absent {
            continue;
        }
        let opposites = matches!(
            (mine, yours),
            (Endings::Crlf, Endings::Lf) | (Endings::Lf, Endings::Crlf)
        );
        let nul = match (ours.contains('\0'), theirs.contains('\0')) {
            (true, true) => Some("both sides contain".to_owned()),
            (true, false) => Some(format!("{target}'s side contains")),
            (false, true) => Some(format!("{source}'s side contains")),
            (false, false) => None,
        };
        if nul.is_some() && !opposites {
            continue;
        }
        let mut line = format!(
            "  {path}: {target} has {}, {source} has {}",
            mine.spelled(),
            yours.spelled()
        );
        if let Some(who) = nul {
            // Named because it is the cause and it is invisible. A file with a NUL in it is binary
            // to git: no end-of-line filter has ever run on it, and that is how one file in a
            // checkout comes to keep endings that none of its siblings have.
            line.push_str(&format!(
                " — and {who} a NUL byte, which is usually why: git classifies a file with a NUL \
                 in it as binary, so no end-of-line filter has ever run on it"
            ));
        }
        said.push(line);
    }
    if said.is_empty() {
        return String::new();
    }
    format!(
        "\nthe queue's note, computed from the two sides while the conflict still existed:\n{}\n\
         a file whose sides disagree about line endings has no line that aligns, so the merge \
         conflicts from its first line to its last however small the real change is. Normalise one \
         side before reading the markers — until then they say nothing about the change.\n",
        said.join("\n")
    )
}

/// Two `cat-file` calls per conflicted path and no more than this many paths: the note is a hint
/// offered on the way past, not an audit, and a merge that conflicts in fifty files must not spend a
/// hundred processes proving it. The shape this catches — a whole checkout's endings against a
/// branch's — is visible in the first file of any conflict it caused.
pub(super) const INSPECTED_PATHS: usize = 8;

/// One conflicted path and the blobs the two sides brought to it. Stage 2 is the target's, because
/// the integration worktree is detached on the target and the source is what was merged in; stage 3
/// is the source's. Stage 1 is the base, and the base is not a side. Paths come in first-seen order.
pub(super) fn sides(unmerged: &str) -> Vec<(String, Option<String>, Option<String>)> {
    let mut paths: Vec<(String, Option<String>, Option<String>)> = Vec::new();
    for line in unmerged.lines() {
        let Some((entry, path)) = line.split_once('\t') else {
            continue;
        };
        let mut fields = entry.split_whitespace();
        let (Some(_mode), Some(sha), Some(stage)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        if paths.iter().all(|(known, _, _)| known != path) {
            paths.push((path.to_owned(), None, None));
        }
        let slot = paths
            .iter_mut()
            .find(|(known, _, _)| known == path)
            .expect("the path was just ensured to be present");
        match stage {
            "2" => slot.1 = Some(sha.to_owned()),
            "3" => slot.2 = Some(sha.to_owned()),
            _ => {}
        }
    }
    paths
}

/// A blob's bytes, as far as they can be carried in a `String`.
pub(super) async fn blob(repo: &Path, sha: &str, deadline: std::time::Instant) -> Option<String> {
    match git(repo, &["cat-file", "blob", sha], deadline).await {
        Ok(shown) if shown.succeeded() => Some(shown.stdout),
        _ => None,
    }
}

/// How a blob ends its lines, as far as the blob alone can say.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub(super) enum Endings {
    /// No line ending at all: one line, or an empty file. Nothing to disagree about.
    Absent,
    Lf,
    Crlf,
    Mixed,
}

impl Endings {
    pub(super) fn of(blob: &str) -> Self {
        let breaks = blob.matches('\n').count();
        if breaks == 0 {
            return Self::Absent;
        }
        // Every CRLF contains an LF, so this can never exceed `breaks` — the equality below is a
        // real "all of them" and not an accident of counting two different things.
        match blob.matches("\r\n").count() {
            0 => Self::Lf,
            carriages if carriages == breaks => Self::Crlf,
            _ => Self::Mixed,
        }
    }

    pub(super) fn spelled(self) -> &'static str {
        match self {
            Self::Absent => "no line endings",
            Self::Lf => "LF",
            Self::Crlf => "CRLF",
            Self::Mixed => "a mixture of CRLF and LF",
        }
    }
}
