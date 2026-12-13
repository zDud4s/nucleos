//! Keeps the ticket queue from filling with the same problem twice.
//!
//! Two checks, both for agent-declared tickets only (the daemon's machine tickets are exempt):
//!
//! - **Attach** ([`find_attach_target`]): a report or claim that would open a new ticket is merged into
//!   a live ticket (parked included) whose title has the same [`fingerprint`], or whose paths overlap
//!   under the same key kind. The agent reworded the slug; the problem is the same.
//! - **Coverage** ([`Coverage`]): a ticket whose paths all lie inside what a spec tree already plans (a
//!   pending start, a live branch, an open node) is not a standalone ticket.
//!
//! `autoclose::revalidate_parked` applies both to the tickets already parked.

use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use sqlx::{SqliteConnection, SqlitePool};

use super::store::{live_rows_on, paths_overlap};
use super::{NewTask, Status, TaskKind, TaskRow};
use crate::tree_job::model::TERMINAL_STATES;
use crate::work_nodes::path_contained;

/// Titles with fewer distinctive tokens than this are not fingerprinted: "fix it" would match anything.
const MIN_TOKENS: usize = 3;

// Single letters stay out of the list: `a.rs` and `b.rs` must fingerprint apart.
const STOP_WORDS: &[&str] = &[
    "an", "and", "are", "as", "at", "be", "been", "but", "by", "can", "do", "does", "for", "from",
    "has", "have", "if", "in", "into", "is", "it", "its", "not", "of", "on", "or", "so", "than",
    "that", "the", "then", "there", "this", "to", "was", "when", "which", "while", "with",
    "without", "da", "das", "de", "do", "dos", "em", "na", "nas", "no", "nos", "os", "ou", "para",
    "por", "que", "se", "um", "uma", "com",
];

/// Hash of the sorted unique tokens of `title` (lowercase, punctuation and stop words dropped), or
/// `None` when fewer than [`MIN_TOKENS`] remain. Two titles that differ only in word order,
/// punctuation, case or filler words fingerprint the same.
pub fn fingerprint(title: &str) -> Option<String> {
    let lowered = title.to_lowercase();
    let tokens: BTreeSet<&str> = lowered
        .split(|c: char| !c.is_alphanumeric())
        .filter(|token| !token.is_empty() && !STOP_WORDS.contains(token))
        .collect();
    if tokens.len() < MIN_TOKENS {
        return None;
    }
    // FNV-1a, 64 bit: stable across Rust versions, unlike `DefaultHasher`, and the value is stored.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in tokens.into_iter().collect::<Vec<_>>().join(" ").bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    Some(format!("{hash:016x}"))
}

/// Whether the ticket is an agent's own (not one of the daemon's machine tickets).
pub(super) fn is_agent_declared(new: &NewTask) -> bool {
    new.kind == TaskKind::Declared && !new.key.is_machine()
}

/// A path general enough to say nothing ("core", "src"): one segment is never evidence of overlap.
fn specific(path: &str) -> bool {
    path.trim_end_matches('/').contains('/')
}

fn touching(mine: &[String], row: &TaskRow) -> bool {
    mine.iter().filter(|path| specific(path)).any(|mine| {
        row.guard_paths
            .iter()
            .chain(&row.hint_paths)
            .filter(|theirs| specific(theirs))
            .any(|theirs| paths_overlap(mine, theirs) || paths_overlap(theirs, mine))
    })
}

/// The live ticket (parked included) a new agent-declared ticket should merge into: the oldest one
/// with the same title fingerprint, else the oldest one under the same key kind (`topic`, `file`, ...)
/// whose guard/hint paths overlap `paths`. `None` when `new` is not agent-declared or nothing matches.
pub(super) async fn find_attach_target(
    conn: &mut SqliteConnection,
    project_id: &str,
    new: &NewTask,
    paths: &[String],
    now: DateTime<Utc>,
) -> sqlx::Result<Option<TaskRow>> {
    if !is_agent_declared(new) {
        return Ok(None);
    }
    let fp = fingerprint(&new.title);
    let mut by_path = None;
    // `live_rows_on` is ordered by id, so the first hit is the oldest. Rows from before `title_fp`
    // existed have no stored fingerprint, so it is computed from the title here.
    for row in live_rows_on(conn, project_id, now).await? {
        if row.status == Status::Probing || row.key.is_machine() || row.key == new.key {
            continue;
        }
        if fp.is_some() && fingerprint(&row.title) == fp {
            return Ok(Some(row));
        }
        if by_path.is_none() && row.key.prefix() == new.key.prefix() && touching(paths, &row) {
            by_path = Some(row);
        }
    }
    Ok(by_path)
}

/// One owner of planned work: its label, its path globs, and the words naming what it is about
/// (branch, pending-start or node title), the evidence beyond path ownership that `covering` demands.
type Owner = (String, Vec<String>, String);

/// What the spec trees already plan or run, as `(label, path globs, topic)` per owner.
#[derive(Debug, Default)]
pub struct Coverage {
    owners: Vec<Owner>,
}

impl Coverage {
    /// Reads the pending starts and live branches of the project's unfinished tree jobs, and the
    /// planned or running nodes of its work trees. Fail-open: an unreadable source is logged and left out.
    pub async fn load(pool: &SqlitePool, project_id: &str) -> Coverage {
        let mut owners = Vec::new();
        match crate::tree_job::store::list_non_terminal(pool).await {
            Ok(jobs) => {
                for job in jobs
                    .into_iter()
                    .filter(|job| job.project_id.as_deref() == Some(project_id))
                {
                    if let Some(pending) = job
                        .manifest
                        .extra
                        .get("pending_starts")
                        .and_then(|value| value.as_object())
                    {
                        for (name, record) in pending {
                            let globs = string_list(record.get("paths"));
                            owners.push((
                                format!("tree {} pending start {name}", job.id),
                                globs,
                                name.clone(),
                            ));
                        }
                    }
                    for (name, branch) in &job.manifest.branches {
                        if !TERMINAL_STATES.contains(&branch.state.as_str()) {
                            owners.push((
                                format!("tree {} branch {name}", job.id),
                                branch.paths.clone(),
                                name.clone(),
                            ));
                        }
                    }
                }
            }
            Err(error) => {
                tracing::warn!(%error, "tickets: could not read the tree jobs for coverage");
            }
        }
        let nodes: sqlx::Result<Vec<(String, String, String)>> = sqlx::query_as(
            "SELECT id, title, owned_paths FROM work_nodes
              WHERE project_id = ? AND parent_id IS NOT NULL AND status IN ('planned', 'running')",
        )
        .bind(project_id)
        .fetch_all(pool)
        .await;
        match nodes {
            Ok(nodes) => {
                for (id, title, owned) in nodes {
                    let globs: Vec<String> = serde_json::from_str(&owned).unwrap_or_default();
                    owners.push((format!("node {id} ({title})"), globs, title));
                }
            }
            Err(error) => {
                tracing::warn!(%error, "tickets: could not read the work nodes for coverage");
            }
        }
        Coverage { owners }
    }

    /// The first owner whose globs contain EVERY one of `paths` (a ticket that also touches
    /// something outside is not covered) AND whose topic shares a distinctive word with `about`
    /// (the ticket's title and key). Path ownership alone proves nothing: a branch that owns a glob
    /// need never touch the problem. `None` for an empty `paths`.
    pub fn covering(&self, paths: &[String], about: &str) -> Option<&str> {
        self.owners_by_paths(paths)
            .find(|(_, topic)| shares_a_word(topic, about))
            .map(|(label, _)| label)
    }

    /// The first owner whose globs contain every one of `paths`, with no topic evidence: the ticket
    /// stays open and is only annotated with it.
    pub fn owning(&self, paths: &[String]) -> Option<&str> {
        self.owners_by_paths(paths).next().map(|(label, _)| label)
    }

    fn owners_by_paths<'a, 'p>(
        &'a self,
        paths: &'p [String],
    ) -> impl Iterator<Item = (&'a str, &'a str)> + use<'a, 'p> {
        self.owners
            .iter()
            .filter(move |(_, globs, _)| {
                !paths.is_empty()
                    && paths.iter().all(|path| {
                        globs.iter().any(|glob| {
                            !glob_too_broad(glob)
                                && path_contained(path.trim_end_matches('/'), glob)
                        })
                    })
            })
            .map(|(label, _, topic)| (label.as_str(), topic.as_str()))
    }
}

/// Words of 4+ characters of `text`, lowercase, stop words dropped.
fn words(text: &str) -> BTreeSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|word| word.chars().count() >= 4 && !STOP_WORDS.contains(word))
        .map(str::to_owned)
        .collect()
}

fn shares_a_word(topic: &str, about: &str) -> bool {
    let topic = words(topic);
    words(about).iter().any(|word| topic.contains(word))
}

/// Fewer literal leading segments than this before a wildcard makes a glob too broad to prove a
/// ticket is already planned (`**`, `core/**`, `core/src/**`): a long-lived owner of one would
/// otherwise close every ticket under it.
const MIN_LITERAL_SEGMENTS: usize = 3;

fn glob_too_broad(glob: &str) -> bool {
    let literal = glob
        .trim_start_matches("./")
        .split('/')
        .take_while(|segment| !segment.contains(['*', '?', '[', '{']))
        .filter(|segment| !segment.is_empty())
        .count();
    let has_wildcard = glob.contains(['*', '?', '[', '{']);
    has_wildcard && literal < MIN_LITERAL_SEGMENTS
}

fn string_list(value: Option<&serde_json::Value>) -> Vec<String> {
    value
        .and_then(|value| value.as_array())
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fingerprint_ignores_case_punctuation_order_and_filler() {
        let a = fingerprint("Flaky retry logic in the sidecar!").unwrap();
        let b = fingerprint("sidecar: retry logic is FLAKY").unwrap();
        assert_eq!(a, b);
        assert_ne!(a, fingerprint("flaky retry logic in the daemon").unwrap());
    }

    #[test]
    fn a_title_with_too_few_distinctive_tokens_has_no_fingerprint() {
        assert_eq!(fingerprint("fix the thing"), None);
        assert_eq!(fingerprint("t"), None);
    }

    #[test]
    fn coverage_needs_every_path_inside_one_owner() {
        let coverage = Coverage {
            owners: vec![
                (
                    "node a".to_owned(),
                    vec!["core/src/task_claims/**".to_owned()],
                    "task claims dedup".to_owned(),
                ),
                (
                    "node b".to_owned(),
                    vec!["shell/src/**".to_owned()],
                    "shell".to_owned(),
                ),
            ],
        };
        let paths = |items: &[&str]| items.iter().map(|p| (*p).to_owned()).collect::<Vec<_>>();
        assert_eq!(
            coverage.covering(
                &paths(&["core/src/task_claims/store.rs"]),
                "claims store bug"
            ),
            Some("node a")
        );
        assert_eq!(
            coverage.covering(
                &paths(&["core/src/task_claims/store.rs", "shell/src/x.ts"]),
                "claims store bug"
            ),
            None
        );
        assert_eq!(
            coverage.covering(&paths(&["core/src/other.rs"]), "claims"),
            None
        );
        assert_eq!(coverage.covering(&[], "claims"), None);
    }

    #[test]
    fn path_ownership_alone_does_not_cover_a_ticket() {
        // Ticket #921: a hot-db branch owning the glob must not swallow a postgate ticket.
        let coverage = Coverage {
            owners: vec![(
                "tree t branch hot-db".to_owned(),
                vec!["core/src/verify/postgate/**".to_owned()],
                "hot-database".to_owned(),
            )],
        };
        let paths = vec!["core/src/verify/postgate/gate.rs".to_owned()];
        assert_eq!(coverage.covering(&paths, "postgate reverts a proof"), None);
        assert_eq!(
            coverage.owning(&paths),
            Some("tree t branch hot-db"),
            "the owner is still found, to annotate the open ticket"
        );
        assert_eq!(
            coverage.covering(&paths, "hot database pool starves postgate"),
            Some("tree t branch hot-db")
        );
        assert_eq!(coverage.owning(&[]), None);
    }

    #[test]
    fn a_broad_owner_glob_covers_nothing_but_a_narrow_one_does() {
        let owner = |glob: &str| Coverage {
            owners: vec![(
                "node".to_owned(),
                vec![glob.to_owned()],
                "resolver vcs".to_owned(),
            )],
        };
        let paths = |item: &str| vec![item.to_owned()];
        for broad in ["**", "core/**", "core/src/**"] {
            assert_eq!(
                owner(broad).covering(&paths("core/src/resolver.rs"), "resolver"),
                None,
                "{broad}"
            );
        }
        assert_eq!(
            owner("core/src/vcs/**").covering(&paths("core/src/vcs/x.rs"), "resolver x"),
            Some("node")
        );
    }
}
