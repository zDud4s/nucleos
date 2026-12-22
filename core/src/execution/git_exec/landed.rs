//! "Already landed", when a landing is one single-parent commit: the `Landed-Branch` / `Landed-Tip`
//! trailers such a commit carries, the questions asked of them, and the message that writes them.
//! Read-only.
//!
//! A squashed branch tip is never an ancestor of its target, so bare ancestry cannot answer. Ancestry
//! stays as the fallback for histories landed with `--no-ff` or fast-forwarded.

use super::*;
use std::collections::HashSet;

pub const LANDED_BRANCH_TRAILER: &str = "Landed-Branch";
/// The trailer naming the spec a landed branch carries out.
const SPEC_TRAILER: &str = "Spec";
pub const LANDED_TIP_TRAILER: &str = "Landed-Tip";

/// How many squashes inside squashes are followed below the target's own first-parent line.
const NESTING_DEPTH: usize = 4;
/// Object ids per git command line; Windows caps one at 32k characters.
const REVS_PER_CALL: usize = 400;
const WORK_SUBJECT_CAP: usize = 20;
/// Branches that are never a rival of the one landing: a tree's leaves and a node's run branches.
const RIVAL_EXEMPT_PREFIXES: [&str; 2] = ["refs/heads/tree/", "refs/heads/nucleos/"];

/// A commit that landed something, and the tips its trailers name.
struct Landing {
    sha: String,
    tips: Vec<String>,
}

/// Whether `tip` is already in `target`: as an ancestor of it, or as (an ancestor of) the
/// `Landed-Tip` of a commit on its first-parent line, followed through nested squashes. A branch that
/// gained commits after it landed is not landed.
pub async fn is_landed(
    repo: &Path,
    tip: &str,
    target: &str,
    deadline: std::time::Instant,
) -> Result<bool, String> {
    if is_ancestor(repo, tip, target, deadline).await? {
        return Ok(true);
    }
    let sha = resolve(repo, tip, deadline).await?;
    let direct = landings(repo, &[target.to_owned()], None, deadline).await?;
    let tips = with_nested(repo, &direct, target, deadline).await?;
    covers(repo, tip, sha.as_deref(), &tips, deadline).await
}

/// The oldest commit on `target`'s first-parent line whose `Landed-Tip` covers `tip`; `None` when
/// `tip` is there by ancestry alone, or is not landed.
pub async fn landing_of(
    repo: &Path,
    tip: &str,
    target: &str,
    deadline: std::time::Instant,
) -> Result<Option<String>, String> {
    if is_ancestor(repo, tip, target, deadline).await? {
        return Ok(None);
    }
    let sha = resolve(repo, tip, deadline).await?;
    let mut direct = landings(repo, &[target.to_owned()], None, deadline).await?;
    direct.reverse();
    let tips = with_nested(repo, &direct, target, deadline).await?;
    if !covers(repo, tip, sha.as_deref(), &tips, deadline).await? {
        return Ok(None);
    }
    // Covering only grows with more landings, so the oldest one that covers is found by bisection.
    let (mut low, mut high) = (1, direct.len());
    while low < high {
        let middle = low + (high - low) / 2;
        let tips = with_nested(repo, &direct[..middle], target, deadline).await?;
        if covers(repo, tip, sha.as_deref(), &tips, deadline).await? {
            high = middle;
        } else {
            low = middle + 1;
        }
    }
    Ok(Some(direct[low - 1].sha.clone()))
}

/// The base to diff `head` against `target` from: the newest commit of `head`'s history that a
/// trailer says is already landed, otherwise `git merge-base head target`.
pub async fn landed_base(
    repo: &Path,
    head: &str,
    target: &str,
    deadline: std::time::Instant,
) -> Result<String, String> {
    let sha = resolve(repo, head, deadline)
        .await?
        .ok_or_else(|| format!("`{head}` is not a commit"))?;
    let range = lines(
        repo,
        &["rev-list", "--topo-order", &sha, "--not", target, "--"],
        deadline,
    )
    .await?;
    if !range.is_empty() {
        let direct = landings(repo, &[target.to_owned()], None, deadline).await?;
        let tips = with_nested(repo, &direct, target, deadline).await?;
        let mut uncovered: HashSet<String> = range.iter().cloned().collect();
        for chunk in tips.chunks(REVS_PER_CALL) {
            let mut args = vec!["rev-list", "--ignore-missing", &sha, "--not", target];
            args.extend(chunk.iter().map(String::as_str));
            args.push("--");
            let left: HashSet<String> = lines(repo, &args, deadline).await?.into_iter().collect();
            uncovered.retain(|commit| left.contains(commit));
        }
        if let Some(landed) = range.into_iter().find(|commit| !uncovered.contains(commit)) {
            return Ok(landed);
        }
    }
    lines(repo, &["merge-base", &sha, target], deadline)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| format!("`{head}` and `{target}` have no merge base"))
}

/// The subjects, oldest first, of the commits a landing of `tip` squashes that are the branch's own:
/// those `tip` adds over `base` and `target` (no merges), minus the ones a rival branch holds too. A
/// tree cut from a sibling's unlanded tip carries the sibling's commits in its history; they are not
/// covered by a `Landed-Tip` yet and are not this branch's work. A rival is a local branch that does
/// not contain `tip`, outside `tree/` and `nucleos/` where a tree's own leaves and runs live. Fails
/// open: when the branches cannot be listed or compared, the whole range is returned.
pub async fn own_work_subjects(
    repo: &Path,
    tip: &str,
    base: &str,
    target: &str,
    deadline: std::time::Instant,
) -> Result<Vec<String>, String> {
    let (not_base, not_target) = (format!("^{base}"), format!("^{target}"));
    let listed = lines(
        repo,
        &[
            "log",
            "--no-merges",
            "--reverse",
            "--format=%H %s",
            tip,
            &not_base,
            &not_target,
            "--",
        ],
        deadline,
    )
    .await?;
    let commits: Vec<(&str, &str)> = listed
        .iter()
        .map(|line| line.split_once(' ').unwrap_or((line.as_str(), "")))
        .collect();
    let rivals = lines(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "--no-contains",
            tip,
            "refs/heads/",
        ],
        deadline,
    )
    .await
    .unwrap_or_default()
    .into_iter()
    .filter(|name| {
        !RIVAL_EXEMPT_PREFIXES
            .iter()
            .any(|prefix| name.starts_with(prefix))
    })
    .collect::<Vec<String>>();
    let mut own: HashSet<String> = commits.iter().map(|(sha, _)| (*sha).to_owned()).collect();
    for chunk in rivals.chunks(REVS_PER_CALL) {
        let mut args = vec![
            "rev-list",
            "--no-merges",
            tip,
            &not_base,
            &not_target,
            "--not",
        ];
        args.extend(chunk.iter().map(String::as_str));
        args.push("--");
        match lines(repo, &args, deadline).await {
            Ok(left) => {
                let left: HashSet<String> = left.into_iter().collect();
                own.retain(|sha| left.contains(sha));
            }
            Err(_) => break,
        }
    }
    Ok(commits
        .into_iter()
        .filter(|(sha, _)| own.contains(*sha))
        .map(|(_, subject)| subject.to_owned())
        .collect())
}

/// The message of the one commit that lands `branch` at `tip`: the subject, the distinct subjects of
/// the work it squashes (autoformat and merge commits, daemon fallbacks and lines naming a ref left
/// out), and the two trailers.
pub fn landing_message(subject: &str, work_subjects: &[String], branch: &str, tip: &str) -> String {
    landing_message_for(subject, work_subjects, branch, tip, None)
}

/// `landing_message`, with a `Spec: <name>` trailer when the landed branch belongs to a spec.
pub fn landing_message_for(
    subject: &str,
    work_subjects: &[String],
    branch: &str,
    tip: &str,
    spec: Option<&str>,
) -> String {
    let mut seen = HashSet::new();
    let work: Vec<String> = work_subjects
        .iter()
        .map(|line| line.trim())
        .filter(|line| {
            !line.is_empty()
                && !super::squash_subject::says_nothing(line)
                && !line.starts_with("merge ")
                && !line.starts_with("chore: merge ")
                && !matches!(
                    *line,
                    "nucleos: autoformat" | "nucleos: autoformat resolution"
                )
        })
        .filter(|line| seen.insert(*line))
        .take(WORK_SUBJECT_CAP)
        .map(|line| format!("- {line}\n"))
        .collect();
    let mut message = format!("{}\n\n", subject.trim_end());
    if !work.is_empty() {
        message.push_str(&work.concat());
        message.push('\n');
    }
    // The ticket the work answered, when a work subject or the subject names one (`Fix ticket #N`).
    let ticket = work_subjects
        .iter()
        .map(String::as_str)
        .chain([subject])
        .find_map(super::squash_subject::ticket_number);
    if let Some(number) = ticket {
        message.push_str(&format!("Ticket: #{number}\n"));
    }
    if let Some(spec) = spec {
        message.push_str(&format!("{SPEC_TRAILER}: {spec}\n"));
    }
    message.push_str(&format!(
        "{LANDED_BRANCH_TRAILER}: {branch}\n{LANDED_TIP_TRAILER}: {tip}\n"
    ));
    message
}

/// The stdout lines of one git command that must succeed.
async fn lines(
    repo: &Path,
    args: &[&str],
    deadline: std::time::Instant,
) -> Result<Vec<String>, String> {
    let result = output(repo, args, deadline).await?;
    if !result.succeeded() {
        return Err(format!(
            "`git {}` failed: {}",
            args.first().copied().unwrap_or_default(),
            result.output_tail.trim()
        ));
    }
    Ok(result
        .stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

async fn output(
    repo: &Path,
    args: &[&str],
    deadline: std::time::Instant,
) -> Result<CommandResult, String> {
    let budget = deadline.saturating_duration_since(std::time::Instant::now());
    if budget.is_zero() {
        return Err(
            "the operation ran out of time before the landings could be checked".to_owned(),
        );
    }
    let arguments: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    run_git(repo, &arguments, budget).await
}

/// The commit `rev` names, or `None` when there is no such commit here.
async fn resolve(
    repo: &Path,
    rev: &str,
    deadline: std::time::Instant,
) -> Result<Option<String>, String> {
    let commit = format!("{rev}^{{commit}}");
    let result = output(
        repo,
        &["rev-parse", "--verify", "--quiet", &commit],
        deadline,
    )
    .await?;
    Ok(result.succeeded().then(|| result.stdout.trim().to_owned()))
}

fn is_object_id(text: &str) -> bool {
    matches!(text.len(), 40 | 64) && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

/// The landing commits on the first-parent lines of `starts`, newest first, stopping at what
/// `exclude` already reaches. One `git rev-list`, not `log`: with every start missing, `log` would
/// fall back to `HEAD`.
async fn landings(
    repo: &Path,
    starts: &[String],
    exclude: Option<&str>,
    deadline: std::time::Instant,
) -> Result<Vec<Landing>, String> {
    let grep = format!("--grep=^{LANDED_TIP_TRAILER}:");
    let format =
        format!("--format=%H%x1f%(trailers:key={LANDED_TIP_TRAILER},valueonly,separator=%x2C)%x1e");
    let mut found = Vec::new();
    for chunk in starts.chunks(REVS_PER_CALL) {
        let mut args = vec![
            "rev-list",
            "--first-parent",
            "--ignore-missing",
            "--no-commit-header",
            &grep,
            &format,
        ];
        args.extend(chunk.iter().map(String::as_str));
        if let Some(exclude) = exclude {
            args.extend(["--not", exclude]);
        }
        args.push("--");
        let listed = lines(repo, &args, deadline).await?.join("\n");
        for record in listed.split('\x1e') {
            let Some((sha, values)) = record.trim().split_once('\x1f') else {
                continue;
            };
            // Only real trailers reach `values`; a message that merely quotes one has none.
            let tips: Vec<String> = values
                .split(',')
                .map(str::trim)
                .filter(|value| is_object_id(value))
                .map(str::to_ascii_lowercase)
                .collect();
            if !tips.is_empty() {
                found.push(Landing {
                    sha: sha.to_owned(),
                    tips,
                });
            }
        }
    }
    Ok(found)
}

/// The tips `direct` names, plus those landed inside them: each tip's own first-parent line, down to
/// [`NESTING_DEPTH`]. A tip whose object is gone is kept and not followed.
async fn with_nested(
    repo: &Path,
    direct: &[Landing],
    target: &str,
    deadline: std::time::Instant,
) -> Result<Vec<String>, String> {
    let mut seen = HashSet::new();
    let mut all: Vec<String> = direct
        .iter()
        .flat_map(|landing| landing.tips.iter())
        .filter(|tip| seen.insert((*tip).clone()))
        .cloned()
        .collect();
    let mut frontier = all.clone();
    for _ in 0..NESTING_DEPTH {
        if frontier.is_empty() {
            break;
        }
        frontier = landings(repo, &frontier, Some(target), deadline)
            .await?
            .into_iter()
            .flat_map(|landing| landing.tips)
            .filter(|tip| seen.insert(tip.clone()))
            .collect();
        all.extend(frontier.iter().cloned());
    }
    Ok(all)
}

/// Whether `tip` is one of `tips` or an ancestor of one. `sha` is `tip` resolved; without it only the
/// exact name can match.
async fn covers(
    repo: &Path,
    tip: &str,
    sha: Option<&str>,
    tips: &[String],
    deadline: std::time::Instant,
) -> Result<bool, String> {
    let name = sha.unwrap_or(tip);
    if tips.iter().any(|landed| landed.eq_ignore_ascii_case(name)) {
        return Ok(true);
    }
    let Some(sha) = sha else {
        return Ok(false);
    };
    for chunk in tips.chunks(REVS_PER_CALL) {
        // Nothing left of `sha` once these are excluded means one of them reaches it.
        let mut args = vec!["rev-list", "--ignore-missing", "-n1", sha, "--not"];
        args.extend(chunk.iter().map(String::as_str));
        args.push("--");
        if lines(repo, &args, deadline).await?.is_empty() {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::git_exec::testkit;
    use std::path::PathBuf;

    fn git_text(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    }

    fn budget() -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(120)
    }

    fn rev(repo: &Path, name: &str) -> String {
        git_text(repo, &["rev-parse", name])
    }

    /// Commits a new file named after `name` and returns the commit.
    fn commit(repo: &Path, name: &str) -> String {
        std::fs::write(repo.join(format!("{name}.txt")), name).expect("write");
        git_text(repo, &["add", "-A"]);
        git_text(repo, &["commit", "-m", name]);
        rev(repo, "HEAD")
    }

    /// Lands `branch` on `target` as one single-parent commit and returns it.
    fn squash(repo: &Path, branch: &str, target: &str) -> String {
        let tip = rev(repo, branch);
        git_text(repo, &["checkout", target]);
        git_text(repo, &["merge", "--squash", branch]);
        let message = landing_message(&format!("land {branch}"), &[], branch, &tip);
        git_text(repo, &["commit", "-m", &message]);
        rev(repo, "HEAD")
    }

    /// `master`, and `feat` two commits ahead of it, checked out on `feat`.
    fn repo_with_feat() -> (tempfile::TempDir, PathBuf) {
        let (container, repo) = testkit::init_contained_repo("landed-");
        git_text(&repo, &["branch", "-M", "master"]);
        git_text(&repo, &["checkout", "-b", "feat"]);
        commit(&repo, "one");
        commit(&repo, "two");
        (container, repo)
    }

    async fn landed(repo: &Path, tip: &str) -> bool {
        is_landed(repo, tip, "master", budget())
            .await
            .expect("answerable")
    }

    async fn base(repo: &Path, head: &str) -> String {
        landed_base(repo, head, "master", budget())
            .await
            .expect("a base")
    }

    async fn landing(repo: &Path, tip: &str) -> Option<String> {
        landing_of(repo, tip, "master", budget())
            .await
            .expect("answerable")
    }

    #[tokio::test]
    async fn the_work_list_leaves_out_commits_a_sibling_branch_holds() {
        let (_container, repo) = testkit::init_contained_repo("own-work-");
        git_text(&repo, &["branch", "-M", "master"]);
        commit(&repo, "base");
        git_text(&repo, &["checkout", "-b", "sibling"]);
        commit(&repo, "sibling-work");
        git_text(&repo, &["checkout", "-b", "feat"]);
        commit(&repo, "own-one");
        git_text(&repo, &["branch", "tree/t/leaf"]);
        commit(&repo, "own-two");
        let subjects = |base: String| {
            let repo = repo.clone();
            async move {
                own_work_subjects(&repo, "feat", &base, "master", budget())
                    .await
                    .expect("answerable")
            }
        };
        let fork = rev(&repo, "master");
        // The sibling is an ancestor of `feat` and the leaf is too: only the sibling is foreign.
        assert_eq!(subjects(fork.clone()).await, ["own-one", "own-two"]);
        // Once the sibling is deleted nothing marks its commit as foreign.
        git_text(&repo, &["branch", "-D", "sibling"]);
        assert_eq!(subjects(fork).await, ["sibling-work", "own-one", "own-two"]);
    }

    #[tokio::test]
    async fn a_squashed_branch_is_landed_until_it_moves_on() {
        let (_container, repo) = repo_with_feat();
        let fork = rev(&repo, "master");
        let first = rev(&repo, "feat~1");
        let tip = rev(&repo, "feat");
        assert!(!landed(&repo, "feat").await);
        assert_eq!(landing(&repo, "feat").await, None);
        assert_eq!(base(&repo, "feat").await, fork);

        let landing_commit = squash(&repo, "feat", "master");
        assert!(landed(&repo, "feat").await);
        assert!(landed(&repo, &first).await);
        assert_eq!(landing(&repo, "feat").await, Some(landing_commit.clone()));
        assert_eq!(base(&repo, "feat").await, tip);

        git_text(&repo, &["checkout", "feat"]);
        commit(&repo, "three");
        assert!(!landed(&repo, "feat").await);
        assert_eq!(landing(&repo, "feat").await, None);
        assert_eq!(base(&repo, "feat").await, tip);
        // A later landing does not replace the oldest one covering the earlier tip.
        squash(&repo, "feat", "master");
        assert_eq!(landing(&repo, &tip).await, Some(landing_commit));
    }

    #[tokio::test]
    async fn a_leaf_squashed_into_a_squashed_feature_is_landed() {
        let (_container, repo) = repo_with_feat();
        git_text(&repo, &["checkout", "-b", "leaf"]);
        let inner = commit(&repo, "leaf-one");
        let leaf = commit(&repo, "leaf-two");
        squash(&repo, "leaf", "feat");
        assert!(!landed(&repo, &leaf).await);
        let landing_commit = squash(&repo, "feat", "master");

        assert!(landed(&repo, &leaf).await);
        assert!(landed(&repo, &inner).await);
        assert_eq!(landing(&repo, &leaf).await, Some(landing_commit));
    }

    #[tokio::test]
    async fn an_ancestor_is_landed_without_a_landing_commit() {
        let (_container, repo) = repo_with_feat();
        let tip = rev(&repo, "feat");
        git_text(&repo, &["checkout", "master"]);
        git_text(&repo, &["merge", "--no-ff", "-m", "merge feat", "feat"]);

        assert!(landed(&repo, "feat").await);
        assert_eq!(landing(&repo, "feat").await, None);
        assert_eq!(base(&repo, "feat").await, tip);
    }

    #[tokio::test]
    async fn a_missing_landed_tip_still_matches_exactly_and_a_quoted_one_does_not_count() {
        let (_container, repo) = repo_with_feat();
        let gone = "0123456789abcdef0123456789abcdef01234567";
        let quoted = rev(&repo, "feat");
        git_text(&repo, &["checkout", "master"]);
        let message = landing_message("land gone", &[], "gone", gone);
        git_text(&repo, &["commit", "--allow-empty", "-m", &message]);
        let landing_commit = rev(&repo, "HEAD");
        let quote = format!("Landed-Tip: {quoted}\n\nLanded-Tip: {quoted}\n\nnot a trailer block");
        git_text(&repo, &["commit", "--allow-empty", "-m", &quote]);

        assert!(landed(&repo, gone).await);
        assert_eq!(landing(&repo, gone).await, Some(landing_commit));
        assert!(!landed(&repo, "feat").await);
    }

    #[test]
    fn the_message_lists_distinct_work_subjects_capped_then_the_trailers() {
        let mut subjects: Vec<String> = [
            "work 0",
            "nucleos: autoformat",
            "nucleos: autoformat resolution",
            "merge a into b",
            "work 0",
        ]
        .map(str::to_owned)
        .to_vec();
        subjects.extend((1..30).map(|n| format!("work {n}")));

        let message = landing_message("subject", &subjects, "tree/a", "abc");

        let listed: String = (0..20).map(|n| format!("- work {n}\n")).collect();
        assert_eq!(
            message,
            format!("subject\n\n{listed}\nLanded-Branch: tree/a\nLanded-Tip: abc\n")
        );
        assert_eq!(
            landing_message("subject", &[], "b", "t"),
            "subject\n\nLanded-Branch: b\nLanded-Tip: t\n"
        );
        // A daemon fallback and a line naming a ref say nothing about the change.
        let noisy = [
            "chore(core): land tree-ticket-1130-1-resolve-trigger-merge".to_owned(),
            "fix(core): merge spec/2026-12-14-x into master".to_owned(),
            "fix(core): keep a".to_owned(),
        ];
        assert_eq!(
            landing_message("subject", &noisy, "b", "t"),
            "subject\n\n- fix(core): keep a\n\nLanded-Branch: b\nLanded-Tip: t\n"
        );
        assert_eq!(
            landing_message_for("subject", &[], "b", "t", Some("2026-12-14-x-design")),
            "subject\n\nSpec: 2026-12-14-x-design\nLanded-Branch: b\nLanded-Tip: t\n"
        );
        let ticketed = ["nucleos(9): slug: Fix ticket #1044: merge it".to_owned()];
        assert_eq!(
            landing_message("fix: merge it", &ticketed, "b", "t"),
            "fix: merge it\n\n- nucleos(9): slug: Fix ticket #1044: merge it\n\nTicket: #1044\nLanded-Branch: b\nLanded-Tip: t\n"
        );
    }
}
