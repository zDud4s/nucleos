//! §spec mapa-do-projeto
//!
//! Recency ordering of decisions: what moved last arrives first.
//!
//! The order is by how recently the decision's anchor code changed, not by importance, which
//! would need a judgement only the owner may make. Recency is a fact of git. Pure except for the
//! `git` call: [`walk`] is the only function here that spawns anything, and [`parse`],
//! [`Walk::age`] and [`order`] run with no repository. Nothing here is a contract with anything:
//! no row stores an ordering and a walk is thrown away after its request.

use crate::execution::git_exec::run_git;
use crate::map::join::Anchored;
use serde::Serialize;
use std::cmp::Reverse;
use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::path::Path;
use std::time::Duration;

/// How many commits back the ordering can see.
///
/// and a sort that silently stops being one is a false portrait. A decision whose anchors last
/// moved a thousand commits ago sorts like one whose anchors never moved; that approximation is
/// why [`Recency::window`] carries the number to the screen.
///
/// Two hundred is the knee measured on this repository (~195 ms, reaching back ~5.5 days): more
/// buys few extra anchor files for real time on a request that also runs `git ls-files`. The walk
/// is O(N), not O(history). Merges are walked and left in; they cost a slot but lose nothing.
pub const WINDOW: usize = 200;

/// How long the walk is given before the ordering is given up on.
///
/// Five seconds, the same ceiling `map_stamp::LS_FILES_TIMEOUT` argues for, on the same request and
/// for the same reason: not a bound on a slow answer but on a hang, and a hang is what whoever is
/// looking at the window cannot tell from an application that has broken. Losing this call costs
/// only the sort.
const WALK_TIMEOUT: Duration = Duration::from_secs(5);

/// What marks a commit's line in the walk's output.
///
/// **A byte git cannot print unquoted at the start of a path**, which is what makes the parse
/// unambiguous rather than heuristic. `git log --format=%ct --name-only` prints a bare timestamp
/// line and then bare path lines, so a file named like a timestamp would read as a header. With
/// `--format=%x1e%ct` only a header starts with U+001E, since `core.quotepath` still C-quotes a
/// control character inside a path. The call uses `-c core.quotepath=false` and not `-z`, which
/// would break that guarantee; an exotic quoted path matches no anchor and reads as *not in the
/// window*.
const RECORD_MARK: char = '\u{1e}';

/// The fixed argv of the walk.
///
/// **One walk and never one per anchor file, which is the entire cost argument of this module.**
/// A per-file `git log` would be ~700 spawns per map open; the answer is sliced per decision by
/// [`Walk::age`]. No pathspecs: they would overflow argv on Windows and unbound the walk, and with
/// nothing after `--` there is no glob to guard against, so `--literal-pathspecs` is absent.
const WALK_ARGV: [&str; 5] = [
    "-c",
    "core.quotepath=false",
    "log",
    "--format=%x1e%ct",
    "--name-only",
];

/// When each path last moved, as far back as the window reaches.
///
/// `commits` is `None` when git would not say, and then there is no window: the list falls back
/// to the order it arrived in and the panel must not claim a number it does not have. The cause
/// (no repository, or git momentarily unhappy) is carried by `MapAnswer::git_would_not_answer`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Walk {
    commits: Option<usize>,
    moved: BTreeMap<String, i64>,
}

/// How long ago one decision's anchor code last moved, in the five states that are not each other.
///
/// **Five, and the four that are not [`Age::Moved`] are the reason this is an enum rather than an
/// `Option<i64>`.** They sort in the same region and mean different things, and a screen that
/// renders four different silences identically gives false confidence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Age {
    /// Inside the window: when the most recent of this decision's anchor files last moved, as a
    /// committer date in Unix seconds. The committer date and not the author date: a commit
    /// rebased onto today's branch moved today.
    Moved { at: i64 },
    /// Anchored, and none of its anchor files moved inside the window.
    ///
    /// Says nothing about how much older — a decision last touched two hundred and one commits ago
    /// and one last touched a thousand are both this, which is the approximation
    /// [`Recency::window`] exists to announce.
    Older,
    /// Nothing to move.
    ///
    /// **A fact about the decision and not about git**, which is why it survives a walk that never
    /// happened: `anchor_digests` gives such a decision `Computed("")` whatever became of the git
    /// call. It sorts last, and means nothing at all names it (not nothing moved lately).
    Unanchored,
    /// Nothing this map can read names it, and something it cannot read does.
    ///
    /// **A fifth value rather than a corner of [`Age::Unanchored`], and the difference is what the
    /// panel is allowed to say.** *Nothing moved because there is nothing to move* is a complete
    /// finding; here the finding is *this map cannot tell*, and "declared, no code" must not be
    /// claimed about a decision a sidecar implements. `foreign` files never enter the recency
    /// itself (the stamp digest does not watch them): [`Walk::age`] reads whether the set is empty,
    /// never when anything in it moved, so this sorts with [`Age::Unanchored`].
    ForeignOnly,
    /// Anchored, and git would not say when anything moved.
    ///
    /// **Never written when there is a window**, so it can only ever mean what it says. Reporting
    /// [`Age::Older`] for a project with no repository would be a claim that the walk looked and
    /// found nothing; a visibly approximate answer is acceptable, a silently wrong one is not.
    Unknown,
}

/// The ordering's window, reported beside the list.
///
/// Beside `junction.decisions` on the wire rather than inside it, because the order the list is in
/// is only half the answer: the other half is which part of it the order is a fact about, and a
/// list carries that nowhere. While anchor sets are broad (a section number cited across many
/// documents), many decisions tie at the newest commit and the head of the list falls back to
/// `spec_slug, ordinal, id`; nothing here may weigh or prefer anchor sets to repair that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Recency {
    /// How many commits the walk asked for, or `None` when git would not say — the number the panel
    /// puts in *"ordered by what moved in the last N commits"*, and the sentence it must not write
    /// when this is absent.
    pub window: Option<usize>,
    /// Where each decision fell in that window, by `decision_id`.
    ///
    /// **A map and never a parallel array**, the rule `MapAnswer::standings` already keeps: two
    /// arrays that must stay index-aligned is a bug waiting for the first re-sort, and this field
    /// exists because of a re-sort.
    pub ages: BTreeMap<i64, Age>,
}

impl Walk {
    /// How long ago the most recent of these anchor files moved.
    ///
    /// **The most recent and not the oldest, the average, or the first.** A decision is as fresh as
    /// the freshest thing under it. `foreign` is read only for whether it is empty, never looked
    /// up in the walk, so a Go file cannot date a decision.
    pub fn age(&self, modules: &[String], foreign: &[String]) -> Age {
        if modules.is_empty() {
            // The order matters and only in this one place: *nothing readable names it* is checked
            // before *git would not say*, because both of these are facts about the DECISION and
            // survive a walk that never happened, exactly as `anchor_digests` gives such a decision
            // `Computed("")` whatever became of the git call. A decision that flapped between
            // `ForeignOnly` and `Unknown` whenever git hiccuped would nag about a fixed fact.
            return if foreign.is_empty() {
                Age::Unanchored
            } else {
                Age::ForeignOnly
            };
        }
        if self.commits.is_none() {
            return Age::Unknown;
        }
        match modules
            .iter()
            .filter_map(|path| self.moved.get(path.as_str()).copied())
            .max()
        {
            Some(at) => Age::Moved { at },
            None => Age::Older,
        }
    }
}

/// One walk of the last [`WINDOW`] commits.
pub async fn walk(root: &Path) -> Walk {
    walk_within(root, WINDOW).await
}

/// The walk, with the window as a parameter so the tests can have one small enough to fall outside
/// of. Private: [`walk`] is the only caller that names [`WINDOW`], so the window used and the one
/// reported cannot disagree.
async fn walk_within(root: &Path, commits: usize) -> Walk {
    let limit = format!("--max-count={commits}");
    let mut argv: Vec<&OsStr> = WALK_ARGV.iter().map(|arg| OsStr::new(*arg)).collect();
    argv.push(OsStr::new(limit.as_str()));

    let answer = match run_git(root, &argv, WALK_TIMEOUT).await {
        Ok(answer) if answer.succeeded() => answer,
        // Both failures are one answer here, and the `warn!` is what keeps that from being silent.
        // A folder that is not a repository exits 128 and so does a repository with no commits yet;
        // `map_stamp::why_not`'s second spawn would tell them apart and there is nothing for a sort
        // to do with the difference. See [`Walk`].
        Ok(answer) => {
            tracing::warn!(
                root = %root.display(),
                commits,
                exit = ?answer.exit_code,
                tail = %answer.output_tail.trim(),
                "git would not walk the recent commits, so the map keeps the order it read the \
                 decisions in"
            );
            return Walk {
                commits: None,
                moved: BTreeMap::new(),
            };
        }
        Err(reason) => {
            tracing::warn!(
                root = %root.display(),
                commits,
                %reason,
                "could not run git to walk the recent commits, so the map keeps the order it read \
                 the decisions in"
            );
            return Walk {
                commits: None,
                moved: BTreeMap::new(),
            };
        }
    };

    Walk {
        commits: Some(commits),
        moved: parse(&answer.stdout),
    }
}

/// A `path → last moved` map out of one walk's output.
///
/// **The maximum and not the first record seen**, although `git log` answers newest first and the
/// two agree today: git's walk order depends on `--date-order` and friends, and a `max` does not.
/// A line this cannot read is skipped and never fails the walk: a dropped line only puts one
/// decision lower in the list.
fn parse(text: &str) -> BTreeMap<String, i64> {
    let mut moved: BTreeMap<String, i64> = BTreeMap::new();
    let mut at: Option<i64> = None;

    for line in text.lines() {
        if let Some(stamp) = line.strip_prefix(RECORD_MARK) {
            // A header this cannot read takes its own commit's paths with it rather than filing
            // them under the previous commit's date, which would report a file as having moved at a
            // time nothing happened to it.
            at = stamp.trim().parse::<i64>().ok();
            continue;
        }
        if line.is_empty() {
            continue;
        }
        // Everything before the first header, and every path of a commit whose header would not
        // parse. Neither can be attributed to anything.
        let Some(when) = at else {
            continue;
        };
        // C-quoted — a path with a control character or a quote in it, which `core.quotepath=false`
        // does not unquote. It matches no anchor path in the spelling the map holds, so entering it
        // under its quoted name would only put a row in this map that nothing can ever look up.
        if line.starts_with('"') {
            continue;
        }
        moved
            .entry(line.to_owned())
            .and_modify(|held| *held = (*held).max(when))
            .or_insert(when);
    }

    moved
}

/// Puts the decisions in recency order and says what that order is a fact about.
///
/// **In place, and both callers of the map share it.** `GET /map` sorts the list the panel reads
/// and `POST /map/triage` sorts the sweep that spends a model call per decision under
/// `MAX_TRIAGE_BATCH`. Takes `Anchored` and not generic paths so a caller cannot fold in
/// [`Anchored::foreign`], which the stamp digest does not watch. The sort is stable: ties (all
/// decisions outside the window or unanchored) keep `map_store::approved`'s `spec_slug, ordinal,
/// id` order, so two readings of an unchanged repository agree.
pub fn order(decisions: &mut [Anchored], walk: &Walk) -> Recency {
    // `watched` and not `modules`: without it a decision whose comment was deleted but whose files
    // were recorded would read as [`Age::Unanchored`] — *nothing to move* — about a decision with
    // real, named, moving code.
    let ages: BTreeMap<i64, Age> = decisions
        .iter()
        .map(|anchored| {
            (
                anchored.decision_id,
                walk.age(&anchored.watched(), &anchored.foreign),
            )
        })
        .collect();

    decisions.sort_by_key(|anchored| {
        // Unreachable: `ages` was built from this very slice one statement ago. `Unknown` is the
        // value that is safe to be wrong with — it claims nothing about git and sorts among the
        // rows the ordering already cannot speak for.
        rank(
            ages.get(&anchored.decision_id)
                .copied()
                .unwrap_or(Age::Unknown),
        )
    });

    Recency {
        window: walk.commits,
        ages,
    }
}

/// The sort key, newest first.
///
/// [`Reverse`] on the timestamp rather than reversing the whole comparison, because only the
/// timestamp runs backwards: the four silences behind it keep their own order, and that order is
/// an argument. [`Age::Older`] is anchored and quiet; [`Age::Unknown`] is anchored and nobody
/// could look; [`Age::Unanchored`] is last because nothing under it could ever move.
/// [`Age::ForeignOnly`] shares `Unanchored`'s rank: neither has a timestamp, so there is nothing to
/// order them by without inventing a judgement about which deserves attention.
fn rank(age: Age) -> (u8, Reverse<i64>) {
    match age {
        Age::Moved { at } => (0, Reverse(at)),
        Age::Older => (1, Reverse(0)),
        Age::Unknown => (2, Reverse(0)),
        Age::Unanchored | Age::ForeignOnly => (3, Reverse(0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::map::intent::Kind;
    use crate::map::join::Anchor;
    use std::process::Command;

    /// A directory in the **system** temp folder, deleted when it drops.
    ///
    /// A `TempDir` and not a `remove_dir_all` at the bottom of the body, for the reason
    /// `map_stamp`'s identical helper gives: `Drop` runs while a panic unwinds and a line at the
    /// bottom of the body does not. Not `git_exec::space_free_tempdir`, which builds under this
    /// checkout and would walk nucleos' own history.
    fn scratch(prefix: &str) -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix(prefix)
            .tempdir()
            .expect("create a temporary directory")
    }

    /// A git command isolated from the machine it runs on: no system or global config (so no
    /// `fsmonitor`, hooks, `gc`, `autocrlf` or template directory of whoever runs the suite), and an
    /// identity and a fixed date from the environment, so no `git config` spawns are needed.
    fn isolated_git(dir: &Path, when: i64) -> Command {
        let stamp = format!("{when} +0000");
        let mut command = Command::new("git");
        command
            .arg("-C")
            .arg(dir)
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.autocrlf=false",
                "-c",
                "gc.auto=0",
                "-c",
                "commit.gpgsign=false",
            ])
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", dir.join(".no-global-gitconfig"))
            .env("GIT_AUTHOR_NAME", "test")
            .env("GIT_AUTHOR_EMAIL", "test@x")
            .env("GIT_COMMITTER_NAME", "test")
            .env("GIT_COMMITTER_EMAIL", "test@x")
            .env("GIT_AUTHOR_DATE", &stamp)
            .env("GIT_COMMITTER_DATE", &stamp);
        command
    }

    fn git_in(dir: &Path, args: &[&str]) {
        let status = isolated_git(dir, OLD)
            .args(args)
            .status()
            .expect("git should start");
        assert!(status.success(), "git {args:?} failed in {}", dir.display());
    }

    fn repository(prefix: &str) -> tempfile::TempDir {
        let dir = scratch(prefix);
        git_in(dir.path(), &["init", "-q"]);
        dir
    }

    fn write(root: &Path, path: &str, contents: &str) {
        let file = root.join(path);
        if let Some(parent) = file.parent() {
            std::fs::create_dir_all(parent).expect("create the file's directory");
        }
        std::fs::write(file, contents).expect("write the file");
    }

    /// One commit at a committer date this test chose.
    ///
    /// **Forged rather than taken from the clock, because the subject of half the tests below is an
    /// ORDER between timestamps** and several commits made in a row land in the same second — which
    /// would leave the assertions passing on the tie-break. `GIT_AUTHOR_DATE` is set too so the two
    /// dates never disagree.
    fn commit_at(root: &Path, message: &str, when: i64) {
        git_in(root, &["add", "-A"]);
        let status = isolated_git(root, when)
            .args(["commit", "-q", "-m", message])
            .status()
            .expect("git should start");
        assert!(status.success(), "commit {message} failed");
    }

    /// A decision naming these anchor files, and nothing else this module reads.
    ///
    /// `ordinal` and `decision_id` are the same number so that a failure prints ids whose position
    /// in `map_store::approved`'s order is readable straight off them — which is the tie-break
    /// every assertion here is measured against.
    fn decision(id: i64, modules: &[&str]) -> Anchored {
        Anchored {
            decision_id: id,
            ordinal: id,
            spec_slug: "a-spec-design".to_owned(),
            section: "## 1 Uma secção".to_owned(),
            text: format!("decision {id}"),
            kind: Kind::Character,
            anchor: if modules.is_empty() {
                Anchor::Silent
            } else {
                Anchor::Ambiguous
            },
            modules: modules.iter().map(|path| (*path).to_owned()).collect(),
            // Nothing written down: every test in this module is about what the COMMENTS say,
            // which is the half of an anchor that has no memory.
            record: None,
            foreign: Vec::new(),
        }
    }

    /// A decision no readable module names, and that a file in a language this map cannot read
    /// does.
    fn named_only_by(id: i64, foreign: &[&str]) -> Anchored {
        Anchored {
            anchor: Anchor::Ambiguous,
            foreign: foreign.iter().map(|path| (*path).to_owned()).collect(),
            ..decision(id, &[])
        }
    }

    /// A decision no comment names, whose files somebody wrote down instead.
    fn anchored_by_record(id: i64, paths: &[&str]) -> Anchored {
        Anchored {
            record: Some(crate::map::store::AnchorRecord {
                paths: paths.iter().map(|path| (*path).to_owned()).collect(),
                source: crate::map::store::AnchorSource::Owner,
                recorded_at: "2026-08-27T10:00:00+00:00".to_owned(),
            }),
            ..decision(id, &[])
        }
    }

    fn ids(decisions: &[Anchored]) -> Vec<i64> {
        decisions.iter().map(|one| one.decision_id).collect()
    }

    /// Three files, each last touched in its own commit. A day apart, so a window that leaves one
    /// outside does so with no argument about clock resolution.
    const OLD: i64 = 1_700_000_000;
    const MIDDLE: i64 = 1_700_086_400;
    const RECENT: i64 = 1_700_172_800;

    fn three_files(prefix: &str) -> tempfile::TempDir {
        let repo = repository(prefix);
        let root = repo.path();
        write(root, "core/src/slow.rs", "//! §1 barely touched\n");
        commit_at(root, "slow", OLD);
        write(root, "core/src/middle.rs", "//! §1 sometimes\n");
        commit_at(root, "middle", MIDDLE);
        write(root, "core/src/quick.rs", "//! §1 often\n");
        commit_at(root, "quick", RECENT);
        repo
    }

    /// A decision anchored only by a record is not told nothing moved.
    ///
    /// **This is the failure that made `watched` necessary here rather than only in the digest.**
    /// Reading `modules` alone it would come back [`Age::Unanchored`] despite real, moving code.
    #[tokio::test]
    async fn a_decision_anchored_only_by_a_record_is_not_told_nothing_moved() {
        let repo = three_files("nucleos-recency-recorded-");
        let walk = walk(repo.path()).await;

        let mut decisions = vec![anchored_by_record(1, &["core/src/quick.rs"])];
        let recency = order(&mut decisions, &walk);

        assert_eq!(
            recency.ages[&1],
            Age::Moved { at: RECENT },
            "the record names a file, and that file moved"
        );
    }

    #[tokio::test]
    async fn the_order_is_by_the_most_recent_of_a_decision_s_anchors() {
        let repo = three_files("nucleos-recency-order-");
        let walked = walk_within(repo.path(), 10).await;

        // Handed over in the worst order for the assertion on purpose: `map_store::approved` sorts
        // by `spec_slug, ordinal, id`, so 1, 2, 3 is exactly what a route that had not been wired to
        // this would leave on the screen, and 3, 2, 1 is the recency order.
        let mut decisions = vec![
            decision(1, &["core/src/slow.rs"]),
            // The one that matters: its newest anchor is the newest file in the repository and its
            // oldest is the oldest, so a `min` — or a `first` over an unsorted anchor list — puts it
            // last instead of first.
            decision(2, &["core/src/slow.rs", "core/src/quick.rs"]),
            decision(3, &["core/src/middle.rs"]),
        ];
        let recency = order(&mut decisions, &walked);

        assert_eq!(ids(&decisions), vec![2, 3, 1], "{recency:?}");
        assert_eq!(recency.window, Some(10));
        assert_eq!(recency.ages.get(&2), Some(&Age::Moved { at: RECENT }));
        assert_eq!(recency.ages.get(&3), Some(&Age::Moved { at: MIDDLE }));
        assert_eq!(recency.ages.get(&1), Some(&Age::Moved { at: OLD }));
    }

    #[tokio::test]
    async fn a_decision_with_no_anchors_sorts_last_rather_than_as_if_it_never_changed() {
        let repo = three_files("nucleos-recency-unanchored-");
        let walked = walk_within(repo.path(), 10).await;

        let mut decisions = vec![
            // First in `approved`'s order, so nothing but the rule below can move it.
            decision(1, &[]),
            decision(2, &["core/src/slow.rs"]),
            decision(3, &["core/src/quick.rs"]),
        ];
        let recency = order(&mut decisions, &walked);

        assert_eq!(ids(&decisions), vec![3, 2, 1], "{recency:?}");

        // **The two facts must not read alike**, which is the whole of this test. *Nothing moved
        // because there is nothing to move* is a pile that exists to be looked at; *nothing moved
        // lately* is a quiet file. One label over both would bury the first among the second.
        assert_eq!(recency.ages.get(&1), Some(&Age::Unanchored));
        assert_ne!(recency.ages.get(&1), recency.ages.get(&2));
    }

    #[tokio::test]
    async fn a_decision_named_only_by_a_sidecar_is_not_told_nothing_implements_it() {
        // `Unanchored`'s sentence is *nothing moved because there is nothing to move*, and that is
        // untrue of a decision implemented only in a Go sidecar: `foreign` is not empty, real code
        // exists, and this map cannot read it.
        let repo = repository("nucleos-recency-foreign-");
        let root = repo.path();
        write(root, "core/src/quick.rs", "//! §1 often\n");
        commit_at(root, "quick", OLD);
        // Committed LAST on purpose. If `foreign` leaked into the recency itself, decision 3 would
        // come back `Moved { at: RECENT }` and sort at the HEAD of the list — sorted by a file
        // `map_stamp::digest` does not watch, which is the two axes disagreeing about one decision.
        write(root, "sidecars/browser/pool/pool.go", "// §1 o pool\n");
        commit_at(root, "sidecar", RECENT);
        let walked = walk_within(root, 10).await;

        let mut arriving = vec![
            decision(1, &["core/src/quick.rs"]),
            decision(2, &[]),
            named_only_by(3, &["sidecars/browser/pool/pool.go"]),
        ];
        let recency = order(&mut arriving, &walked);

        assert_eq!(recency.ages.get(&3), Some(&Age::ForeignOnly), "{recency:?}");
        // **Said the other way round as well, because this is the assertion that would rot
        // silently.** The value has to differ from the one beside it — decision 2 genuinely has
        // nothing — and must not carry the sidecar's timestamp.
        assert_ne!(recency.ages.get(&3), recency.ages.get(&2));
        assert_ne!(recency.ages.get(&3), Some(&Age::Moved { at: RECENT }));
        assert_eq!(ids(&arriving), vec![1, 2, 3], "{recency:?}");

        // And the two silences share a RANK rather than merely sitting next to each other: with no
        // timestamp under either, arrival order decides between them, in both directions. A
        // `ForeignOnly` given a rank of its own would pass the assertion above and flip this one.
        let mut reversed = vec![
            decision(1, &["core/src/quick.rs"]),
            named_only_by(3, &["sidecars/browser/pool/pool.go"]),
            decision(2, &[]),
        ];
        let again = order(&mut reversed, &walked);

        assert_eq!(ids(&reversed), vec![1, 3, 2], "{again:?}");
    }

    #[tokio::test]
    async fn a_path_older_than_the_window_sorts_with_the_others_older_than_the_window() {
        let repo = three_files("nucleos-recency-window-");

        // A window of one commit: `quick.rs` is inside it, `middle.rs` and `slow.rs` are both
        // outside — a day apart in the repository, one age here.
        let walked = walk_within(repo.path(), 1).await;

        let mut decisions = vec![
            decision(1, &["core/src/middle.rs"]),
            decision(2, &["core/src/slow.rs"]),
            decision(3, &["core/src/quick.rs"]),
            decision(4, &[]),
        ];
        let recency = order(&mut decisions, &walked);

        // Inside the window first; then the two outside it, in the order they arrived rather than
        // in an order git was never asked for; then the one with nothing to move.
        assert_eq!(ids(&decisions), vec![3, 1, 2, 4], "{recency:?}");
        assert_eq!(recency.ages.get(&1), Some(&Age::Older));
        assert_eq!(recency.ages.get(&2), Some(&Age::Older));
        assert_eq!(recency.ages.get(&3), Some(&Age::Moved { at: RECENT }));

        // And how far the walk could see reaches the caller, so the panel can say *ordered by what
        // moved in the last N commits* rather than implying the sort is total. Two of these four
        // rows are ordered by nothing at all.
        assert_eq!(recency.window, Some(1));
    }

    #[tokio::test]
    async fn two_readings_of_an_unchanged_repository_agree() {
        let repo = three_files("nucleos-recency-stable-");
        let root = repo.path();

        // Six decisions of which four tie: two outside a one-commit window and two with no anchor
        // at all. Ties are most of a real map, so a sort that shuffled them would change the shape
        // of the screen between two reads of a repository nothing had changed.
        let build = || {
            vec![
                decision(1, &["core/src/slow.rs"]),
                decision(2, &[]),
                decision(3, &["core/src/middle.rs"]),
                decision(4, &["core/src/quick.rs"]),
                decision(5, &[]),
                decision(6, &["core/src/slow.rs"]),
            ]
        };

        let first_walk = walk_within(root, 1).await;
        let mut first = build();
        let first_recency = order(&mut first, &first_walk);

        let second_walk = walk_within(root, 1).await;
        let mut second = build();
        let second_recency = order(&mut second, &second_walk);

        assert_eq!(ids(&first), ids(&second), "{first_recency:?}");
        assert_eq!(first_recency, second_recency);

        // Not merely equal to each other — equal to `map_store::approved`'s order within each
        // group, which is the order the decisions arrived in. An unstable sort can be perfectly
        // deterministic and be neither.
        assert_eq!(ids(&first), vec![4, 1, 3, 6, 2, 5], "{first_recency:?}");
    }

    #[tokio::test]
    async fn one_walk_and_not_one_per_decision() {
        let repo = repository("nucleos-recency-one-walk-");
        let root = repo.path();

        // Twenty anchor files over four commits, and twenty-five decisions naming them. The obvious
        // implementation — `git log -1 --format=%ct -- <path>` per anchor — costs one spawn per
        // FILE, which is ~700 on this repository; the loop-per-decision variant costs one per
        // decision. Both pass every other test in this module, which is why this one asserts a cost
        // (the process count) rather than the ordering.
        let files: Vec<String> = (0..20)
            .map(|which| format!("core/src/anchor-{which:02}.rs"))
            .collect();
        for (which, path) in files.iter().enumerate() {
            write(root, path, &format!("//! §1 anchor {which}\n"));
            if which % 5 == 4 {
                commit_at(root, &format!("batch {which}"), OLD + which as i64 * 100);
            }
        }

        let mut decisions: Vec<Anchored> = (0..25)
            .map(|id| {
                let named: Vec<&str> = files
                    .iter()
                    .skip(id as usize % 5)
                    .step_by(3)
                    .map(String::as_str)
                    .collect();
                decision(id, &named)
            })
            .collect();

        // Read before and after rather than against zero: this fixture builds its repository with
        // `std::process::Command`, which the counter does not see, and nothing says a later helper
        // will not go through `run_git` instead.
        let before = crate::execution::git_exec::spawns::against(root);
        let walked = walk_within(root, 50).await;
        let recency = order(&mut decisions, &walked);

        assert_eq!(
            crate::execution::git_exec::spawns::against(root) - before,
            1,
            "twenty-five decisions over twenty anchor files must cost ONE git process, and the \
             ordering itself must cost none"
        );

        // And that one walk answered, so the count above is not one spawn that failed and a list
        // left in the order it arrived — which would satisfy the assertion above perfectly.
        assert_eq!(recency.window, Some(50));
        assert!(
            recency
                .ages
                .values()
                .any(|age| matches!(age, Age::Moved { .. })),
            "{recency:?}"
        );
    }

    #[tokio::test]
    async fn a_folder_that_is_not_a_repository_orders_without_failing() {
        // A project added from outside has no repository, and the map has to draw itself anyway.
        // `%TEMP%` is not inside a repository on this machine — measured, and
        // `map_stamp`'s `scratch` records where.
        let outside = scratch("nucleos-recency-no-repo-");
        let walked = walk_within(outside.path(), 10).await;

        let mut decisions = vec![
            decision(1, &["core/src/slow.rs"]),
            decision(2, &[]),
            decision(3, &["core/src/quick.rs"]),
        ];
        let recency = order(&mut decisions, &walked);

        // Falling back to `map_store::approved`'s order is fine; failing the map is not.
        assert_eq!(ids(&decisions), vec![1, 3, 2], "{recency:?}");

        // **`None` and not `Some(10)`**, because the panel's sentence would be a claim about a walk
        // that never happened: *ordered by what moved in the last 10 commits*, over a list ordered
        // by nothing of the sort.
        assert_eq!(recency.window, None);

        // And **`Unknown` rather than `Older`**, which is the same rule one level down: `Older` says
        // the walk looked and found nothing, and nothing looked. The decision with no anchors keeps
        // `Unanchored` regardless — that is a fact about the decision, exactly as `anchor_digests`
        // gives it `Computed("")` whatever became of the git call.
        assert_eq!(recency.ages.get(&1), Some(&Age::Unknown));
        assert_eq!(recency.ages.get(&2), Some(&Age::Unanchored));
    }

    /// The ambiguity [`RECORD_MARK`] exists for, on the two inputs that produce it.
    ///
    /// A file called `1700000000` at the repository root is a path that reads exactly like a commit
    /// header, and a merge commit prints no paths at all — which defeats the other obvious rule,
    /// *a line followed by a blank one is a header*.
    #[test]
    fn a_file_named_like_a_timestamp_is_a_path_and_not_a_commit() {
        let text = concat!(
            "\u{1e}1700172800\n",
            "\n",
            "1700000000\n",
            "core/src/quick.rs\n",
            "\u{1e}1700086400\n",
            "\n",
            "\u{1e}1700000000\n",
            "\n",
            "core/src/slow.rs\n",
        );
        let read = parse(text);

        assert_eq!(read.get("1700000000"), Some(&1_700_172_800));
        assert_eq!(read.get("core/src/quick.rs"), Some(&1_700_172_800));
        assert_eq!(read.get("core/src/slow.rs"), Some(&1_700_000_000));
        assert_eq!(read.len(), 3, "{read:?}");
    }

    /// A path in two commits is dated by the newer of them, whichever order the walk hands them
    /// over in.
    #[test]
    fn a_path_touched_twice_carries_the_more_recent_of_the_two() {
        let newest_first = parse(concat!(
            "\u{1e}1700172800\n\ncore/src/quick.rs\n",
            "\u{1e}1700000000\n\ncore/src/quick.rs\n",
        ));
        let oldest_first = parse(concat!(
            "\u{1e}1700000000\n\ncore/src/quick.rs\n",
            "\u{1e}1700172800\n\ncore/src/quick.rs\n",
        ));

        assert_eq!(newest_first.get("core/src/quick.rs"), Some(&1_700_172_800));
        assert_eq!(newest_first, oldest_first);
    }
}
