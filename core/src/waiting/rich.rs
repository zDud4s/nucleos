//! Evidence the plain builders leave out, read at build time (spec chunk 16): the commits a push
//! would publish (D11) and a run's per-file diff for a fence-park item (§S4.9). Every read fails
//! open: a git problem means the evidence is simply absent, never a missing item.

use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::Value;

use super::{Evidence, FileRow, ItemType, Link, LinkTarget, WaitingItem};
use crate::execution::git_exec::git_read;
use crate::execution::run_diff::RunDiff;

/// D11: at most this many commits are listed.
const COMMITS_MAX: usize = 20;
/// The longest a commit subject runs.
const SUBJECT_MAX: usize = 120;
/// How long the git calls of one push may take together.
const GIT_BUDGET: Duration = Duration::from_secs(5);
/// Starts each commit in the log output; a byte no subject or path holds.
const COMMIT_MARK: char = '\u{1}';

fn plus(count: i64) -> String {
    format!("+{count}")
}

fn minus(count: i64) -> String {
    format!("\u{2212}{count}")
}

/// Rows of `git log --numstat --format=%x01%h%x09%s`: one per commit, with its subject, short hash
/// as `note` and the sum of its numstat lines. A binary file (`-`) counts as 0.
pub fn parse_commit_log(text: &str) -> Vec<FileRow> {
    let mut rows: Vec<FileRow> = Vec::new();
    let mut counts: Vec<(i64, i64)> = Vec::new();
    for line in text.lines() {
        if let Some(head) = line.strip_prefix(COMMIT_MARK) {
            let (hash, subject) = head.split_once('\t').unwrap_or((head, ""));
            let subject: String = subject.trim().chars().take(SUBJECT_MAX).collect();
            rows.push(FileRow {
                text: subject.replace(['<', '>'], ""),
                add: String::new(),
                del: String::new(),
                note: Some(hash.trim().to_owned()),
            });
            counts.push((0, 0));
            continue;
        }
        let mut parts = line.splitn(3, '\t');
        let (Some(added), Some(removed), Some(_path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if let Some(last) = counts.last_mut() {
            last.0 += added.parse::<i64>().unwrap_or(0);
            last.1 += removed.parse::<i64>().unwrap_or(0);
        }
    }
    for (row, (added, removed)) in rows.iter_mut().zip(counts) {
        row.add = plus(added);
        row.del = minus(removed);
    }
    rows.truncate(COMMITS_MAX);
    rows
}

/// The commits `HEAD` has that its upstream (or `origin/<branch>`) does not, newest first, read in
/// the run's `cwd`. A missing directory, upstream or git gives none.
pub async fn push_commits(cwd: &str, branch: &str) -> Vec<FileRow> {
    let dir = Path::new(cwd);
    if cwd.is_empty() || !dir.is_dir() {
        return Vec::new();
    }
    let deadline = Instant::now() + GIT_BUDGET;
    let mut ranges = vec!["@{upstream}..HEAD".to_owned()];
    if !branch.trim().is_empty() {
        ranges.push(format!("origin/{}..HEAD", branch.trim()));
    }
    for range in ranges {
        let args = [
            "log",
            "-n",
            "20",
            "--numstat",
            "--format=%x01%h%x09%s",
            range.as_str(),
            "--",
        ];
        if let Ok(result) = git_read(dir, &args, deadline).await
            && result.succeeded()
        {
            return parse_commit_log(&result.stdout);
        }
    }
    Vec::new()
}

/// Puts the commits first in the item's evidence. No commits changes nothing.
pub fn attach_commits(item: &mut WaitingItem, rows: Vec<FileRow>) {
    if rows.is_empty() {
        return;
    }
    let count = rows.len();
    item.evidence.insert(
        0,
        Evidence::Commits {
            summary: Some(format!(
                "{count} commit{} ahead of origin",
                if count == 1 { "" } else { "s" }
            )),
            rows,
        },
    );
}

/// Fills a fence-park item's per-file `+n −n` from the run's diff and adds the "Diff +n −n" link
/// (the sums over the whole diff) to the run's Diff tab. Only a `paths` item takes it, and an empty
/// diff changes nothing: a figure that was not read is never invented.
pub fn apply_diff(item: &mut WaitingItem, run_id: u64, diff: &RunDiff) {
    if item.item_type != ItemType::Paths || diff.files.is_empty() {
        return;
    }
    for block in &mut item.evidence {
        let Evidence::Files { rows, .. } = block else {
            continue;
        };
        for row in rows {
            let path = row.text.trim_matches('`');
            if let Some(file) = diff.files.iter().find(|file| file.path == path) {
                row.add = plus(file.added);
                row.del = minus(file.removed);
            }
        }
    }
    let route = format!("/runs/{run_id}");
    item.links
        .retain(|link| !(link.target.route == route && link.label.starts_with("Diff")));
    item.links.push(Link {
        label: format!(
            "Diff {} {}",
            plus(diff.total_added()),
            minus(diff.total_removed())
        ),
        target: LinkTarget {
            route,
            search: Some(serde_json::Map::from_iter([(
                "tab".to_owned(),
                Value::String("diff".to_owned()),
            )])),
        },
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::run_diff::DiffFile;
    use crate::waiting::item::{Category, Queue};

    #[test]
    fn a_commit_log_gives_one_row_per_commit_with_summed_counts() {
        let log = "\u{1}abc1234\tFix the <b>thing</b>\n\n3\t1\ta.rs\n-\t-\timg.png\n\n\u{1}def5678\tSecond\n\n2\t0\tb.rs\n";
        let rows = parse_commit_log(log);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].text, "Fix the bthing/b");
        assert_eq!(rows[0].note.as_deref(), Some("abc1234"));
        assert_eq!(
            (rows[0].add.as_str(), rows[0].del.as_str()),
            ("+3", "\u{2212}1")
        );
        assert_eq!(
            (rows[1].add.as_str(), rows[1].del.as_str()),
            ("+2", "\u{2212}0")
        );
    }

    #[test]
    fn a_commit_log_keeps_at_most_twenty_and_empty_text_gives_none() {
        let log: String = (0..25).map(|i| format!("\u{1}h{i}\ts{i}\n")).collect();
        assert_eq!(parse_commit_log(&log).len(), 20);
        assert!(parse_commit_log("").is_empty());
    }

    fn blank_item(item_type: ItemType) -> WaitingItem {
        let mut item = crate::waiting::build::blank(
            "x".to_owned(),
            item_type,
            "T",
            Category::Other,
            Queue::Decisions,
        );
        item.evidence = vec![Evidence::Files {
            summary: None,
            rows: vec![
                FileRow {
                    text: "`a.rs`".into(),
                    add: String::new(),
                    del: String::new(),
                    note: None,
                },
                FileRow {
                    text: "`z.rs`".into(),
                    add: String::new(),
                    del: String::new(),
                    note: None,
                },
            ],
        }];
        item
    }

    fn diff() -> RunDiff {
        RunDiff {
            v: 1,
            base: String::new(),
            head: String::new(),
            files: vec![
                DiffFile {
                    path: "a.rs".into(),
                    added: 5,
                    removed: 2,
                    status: "modified",
                },
                DiffFile {
                    path: "b.rs".into(),
                    added: 1,
                    removed: 0,
                    status: "added",
                },
            ],
            truncated: false,
        }
    }

    #[test]
    fn a_diff_fills_the_rows_it_knows_and_adds_the_diff_link() {
        let mut item = blank_item(ItemType::Paths);
        apply_diff(&mut item, 7, &diff());
        let Evidence::Files { rows, .. } = &item.evidence[0] else {
            panic!("files")
        };
        assert_eq!(rows[0].add, "+5");
        assert_eq!(rows[0].del, "\u{2212}2");
        assert_eq!(rows[1].add, "");
        let link = item.links.last().unwrap();
        assert_eq!(link.label, "Diff +6 \u{2212}2");
        assert_eq!(link.target.route, "/runs/7");
        assert_eq!(link.target.search.as_ref().unwrap()["tab"], "diff");
    }

    #[test]
    fn an_empty_diff_or_another_type_changes_nothing() {
        let mut item = blank_item(ItemType::Paths);
        let mut empty = diff();
        empty.files.clear();
        apply_diff(&mut item, 7, &empty);
        assert!(item.links.is_empty());
        let mut other = blank_item(ItemType::Question);
        apply_diff(&mut other, 7, &diff());
        assert!(other.links.is_empty());
    }

    #[test]
    fn commits_go_first_and_none_changes_nothing() {
        let mut item = blank_item(ItemType::Push);
        attach_commits(&mut item, Vec::new());
        assert_eq!(item.evidence.len(), 1);
        let row = FileRow {
            text: "s".into(),
            add: "+1".into(),
            del: "\u{2212}0".into(),
            note: Some("abc".into()),
        };
        attach_commits(&mut item, vec![row]);
        let Evidence::Commits { summary, .. } = &item.evidence[0] else {
            panic!("commits")
        };
        assert_eq!(summary.as_deref(), Some("1 commit ahead of origin"));
        assert_eq!(item.evidence.len(), 2);
    }

    #[tokio::test]
    async fn a_missing_directory_gives_no_commits() {
        assert!(push_commits("Z:/no/such/dir", "x").await.is_empty());
        assert!(push_commits("", "x").await.is_empty());
    }
}
