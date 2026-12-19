//! Recognisers for known free-text decision templates (fence park, land-owner merge).
//!
//! A producer that still parks with free text is recognised here and given a payload, so its item
//! carries evidence and choices instead of the §S4.6 fallback. The land-owner merge needs none: its
//! item is built from the decision id and the queue request (`build::land_owner_item`).
//! A figure the text did not state is left out, never invented.

use serde_json::{Value, json};
use sqlx::SqlitePool;

use super::{Choice, Evidence, FileRow, Impact, Link, LinkTarget, Tone};

/// Marks the refusal text `tree_job::path_fence::check_leaf_diff` writes.
const FENCE_MARK: &str = "outside its declared paths [";

/// Answer a "Widen paths" choice sends: `decisions::widens_by_text` reads the leading word.
pub const WIDEN_ANSWER: &str = "widen";

/// Answer a "Revert files" choice sends (D10): text for the leaf, no new daemon action.
pub const REVERT_ANSWER: &str =
    "Revert the changes to the files outside your declared paths, then run again.";

/// Whether `question` is a path-fence refusal that names files outside the paths.
pub fn is_fence_park(question: &str) -> bool {
    question.contains("cannot merge into") && question.contains(FENCE_MARK)
}

/// The globs a fence refusal lists as the declared paths, in order.
pub fn fence_globs(question: &str) -> Vec<String> {
    let Some(start) = question.find(FENCE_MARK) else {
        return Vec::new();
    };
    let rest = &question[start + FENCE_MARK.len()..];
    let Some(close) = rest.find(']') else {
        return Vec::new();
    };
    rest[..close]
        .split(", ")
        .map(|glob| glob.trim().to_owned())
        .filter(|glob| !glob.is_empty())
        .collect()
}

fn code(text: &str) -> String {
    format!("`{text}`")
}

fn run_links(run_id: Option<u64>) -> Vec<Link> {
    let Some(id) = run_id else {
        return Vec::new();
    };
    vec![
        Link {
            label: "Last steps".to_owned(),
            target: LinkTarget {
                route: format!("/runs/{id}"),
                search: Some(serde_json::Map::from_iter([(
                    "tab".to_owned(),
                    Value::String("steps".to_owned()),
                )])),
            },
        },
        Link {
            label: format!("Run #{id}"),
            target: LinkTarget {
                route: format!("/runs/{id}"),
                search: None,
            },
        },
    ]
}

/// The JSON a fence-park decision stores. `files` are the files named outside the paths (empty
/// gives `None`: nothing to show); `run_id` is the leaf's run, for the links.
pub fn fence_payload(question: &str, files: &[String], run_id: Option<u64>) -> Option<Value> {
    if files.is_empty() || !is_fence_park(question) {
        return None;
    }
    let globs = fence_globs(question);
    let count = files.len();
    let summary = format!(
        "{count} file{} outside the declared paths",
        if count == 1 { "" } else { "s" }
    );
    // Per-file +/- counts come from the run diff (§S4.9) when the item is built; none here.
    let rows: Vec<FileRow> = files
        .iter()
        .map(|file| FileRow {
            text: code(file),
            add: String::new(),
            del: String::new(),
            note: None,
        })
        .collect();
    let evidence = vec![Evidence::Files {
        summary: Some(summary.clone()),
        rows,
    }];
    let choices = vec![
        Choice {
            id: "widen".to_owned(),
            label: "Widen paths".to_owned(),
            past: "Widened".to_owned(),
            consequence: format!(
                "{} join{} the leaf's paths; the merge goes on.",
                if count == 1 {
                    "The file"
                } else {
                    "These files"
                },
                if count == 1 { "s" } else { "" }
            ),
            tone: Tone::Affirm,
            is_proposal: false,
            answer: Some(WIDEN_ANSWER.to_owned()),
        },
        Choice {
            id: "revert".to_owned(),
            label: "Revert files".to_owned(),
            past: "Reverted".to_owned(),
            consequence: "The leaf is sent back to undo the changes outside its paths.".to_owned(),
            tone: Tone::Neutral,
            is_proposal: false,
            answer: Some(REVERT_ANSWER.to_owned()),
        },
    ];
    let cause = if globs.is_empty() {
        "The leaf changed files outside its declared paths.".to_owned()
    } else {
        format!(
            "The leaf declared only {} but also changed {}.",
            globs.iter().map(|g| code(g)).collect::<Vec<_>>().join(", "),
            if count == 1 {
                "another file"
            } else {
                "other files"
            }
        )
    };
    let impact = Impact {
        text: "Parked until you answer".to_owned(),
        blocks: true,
    };
    Some(json!({
        "type": "paths",
        "cause": cause,
        "impact": impact,
        "summary": summary,
        "evidence": evidence,
        "choices": choices,
        "answerable": true,
        "answer_consequence": "Give the leaf a different instruction.",
        "links": run_links(run_id),
    }))
}

/// Answer a "Try again" choice sends: the node runs again and its branch is merged anew.
pub const RETRY_ANSWER: &str = "Try the merge again.";

/// Choice id of "Drop branch": `choose` answers it through `decisions::answer_dropping`.
pub const DROP_CHOICE: &str = "drop";

/// Answer a "Drop branch" choice records on the decision.
pub const DROP_ANSWER: &str = "drop the branch";

/// Whether `question` is the park `merge_recovery::on_not_merged` writes for a merge that failed.
pub fn is_merge_failed_park(question: &str) -> bool {
    question.starts_with("The merge of branch ") && question.contains(" failed")
}

/// The payload of a merge-failed park: "Try again" and "Drop branch".
pub fn merge_failed_payload(question: &str, run_id: Option<u64>) -> Option<Value> {
    if !is_merge_failed_park(question) {
        return None;
    }
    let choices = vec![
        Choice {
            id: "retry".to_owned(),
            label: "Try again".to_owned(),
            past: "Retrying".to_owned(),
            consequence: "The merge is tried again.".to_owned(),
            tone: Tone::Affirm,
            is_proposal: false,
            answer: Some(RETRY_ANSWER.to_owned()),
        },
        Choice {
            id: DROP_CHOICE.to_owned(),
            label: "Drop branch".to_owned(),
            past: "Dropped".to_owned(),
            consequence: "The branch is abandoned and nothing of it lands.".to_owned(),
            tone: Tone::Neutral,
            is_proposal: false,
            answer: Some(DROP_ANSWER.to_owned()),
        },
    ];
    Some(json!({
        "cause": question,
        "impact": Impact { text: "Parked until you answer".to_owned(), blocks: true },
        "choices": choices,
        "answerable": true,
        "answer_consequence": "Give the leaf a different instruction.",
        "links": run_links(run_id),
    }))
}

/// The payload a known free-text template implies, for a decision stored without one (§S4.3 b).
/// The fence refusal and the failed merge have a template; the land-owner merge is fused with its
/// queue request in `item_build::land_owner_item` and needs none.
pub fn recognise(question: &str, run_id: Option<u64>) -> Option<Value> {
    if is_merge_failed_park(question) {
        return merge_failed_payload(question, run_id);
    }
    if !is_fence_park(question) {
        return None;
    }
    let files = crate::tree_job::path_fence::files_named_in(question);
    fence_payload(question, &files, run_id)
}

/// Gives back the `answer` text of the choices a payload stored. `Choice::answer` is
/// `#[serde(skip)]`, so a payload read from the database has none; `choose` needs it. The rule is by
/// choice id: `widen` -> [`WIDEN_ANSWER`], `revert` -> [`REVERT_ANSWER`] (the `paths` choices).
/// `gate_red`'s only choice (`reopen`) has no fixed text: it is answered with the owner's own words.
pub fn restore_answers(choices: &mut [Choice]) {
    for choice in choices {
        if choice.answer.is_some() {
            continue;
        }
        choice.answer = match choice.id.as_str() {
            "widen" => Some(WIDEN_ANSWER.to_owned()),
            "revert" => Some(REVERT_ANSWER.to_owned()),
            "retry" => Some(RETRY_ANSWER.to_owned()),
            DROP_CHOICE => Some(DROP_ANSWER.to_owned()),
            _ => None,
        };
    }
}

/// [`fence_payload`] for a park of `node`, as a JSON string; looks the node's run up itself.
pub async fn fence_park_payload(
    pool: &SqlitePool,
    node: &str,
    question: &str,
    files: &[String],
) -> Option<String> {
    if files.is_empty() || !is_fence_park(question) {
        return None;
    }
    let run: Option<Option<i64>> =
        sqlx::query_scalar("SELECT CAST(run_id AS INTEGER) FROM work_nodes WHERE id = ?")
            .bind(node)
            .fetch_optional(pool)
            .await
            .unwrap_or(None);
    let run = run.flatten().and_then(|id| u64::try_from(id).ok());
    fence_payload(question, files, run).map(|value| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const REFUSAL: &str = "Branch api cannot merge into feat/tree: it changed files outside its declared paths [core/src/api.rs, core/src/b/**]: core/src/hooks/pretool.rs, core/src/hooks/other.rs. Move that change to the branch that owns those paths, or have the parent widen this branch's paths.";

    fn files() -> Vec<String> {
        vec![
            "core/src/hooks/pretool.rs".to_owned(),
            "core/src/hooks/other.rs".to_owned(),
        ]
    }

    #[test]
    fn a_fence_refusal_is_recognised_and_its_globs_read() {
        assert!(is_fence_park(REFUSAL));
        assert!(!is_fence_park("What should the retry limit be?"));
        assert_eq!(fence_globs(REFUSAL), ["core/src/api.rs", "core/src/b/**"]);
    }

    #[test]
    fn the_paths_payload_lists_files_and_offers_widen_or_revert() {
        let p = fence_payload(REFUSAL, &files(), Some(31011)).unwrap();
        assert_eq!(p["type"], "paths");
        assert_eq!(p["summary"], "2 files outside the declared paths");
        assert_eq!(p["evidence"][0]["kind"], "files");
        assert_eq!(p["evidence"][0]["rows"].as_array().unwrap().len(), 2);
        assert_eq!(
            p["evidence"][0]["rows"][0]["text"],
            "`core/src/hooks/pretool.rs`"
        );
        let labels: Vec<&str> = p["choices"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["label"].as_str().unwrap())
            .collect();
        assert_eq!(labels, ["Widen paths", "Revert files"]);
        assert_eq!(p["answerable"], true);
        assert_eq!(p["impact"]["blocks"], true);
        assert_eq!(p["links"][0]["target"]["search"]["tab"], "steps");
    }

    #[test]
    fn no_files_or_another_question_gives_no_payload() {
        assert!(fence_payload(REFUSAL, &[], None).is_none());
        assert!(fence_payload("Anything else?", &files(), None).is_none());
        let p = fence_payload(REFUSAL, &files(), None).unwrap();
        assert_eq!(p["links"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn a_fence_text_is_recognised_and_other_text_is_not() {
        let p = recognise(REFUSAL, Some(5)).unwrap();
        assert_eq!(p["type"], "paths");
        assert_eq!(p["evidence"][0]["rows"].as_array().unwrap().len(), 2);
        assert!(recognise("What should the retry limit be?", None).is_none());
    }

    #[test]
    fn restore_answers_refills_the_paths_choices() {
        let p = fence_payload(REFUSAL, &files(), None).unwrap();
        let mut choices: Vec<Choice> = serde_json::from_value(p["choices"].clone()).unwrap();
        assert!(choices.iter().all(|c| c.answer.is_none()));
        restore_answers(&mut choices);
        assert_eq!(choices[0].answer.as_deref(), Some(WIDEN_ANSWER));
        assert_eq!(choices[1].answer.as_deref(), Some(REVERT_ANSWER));
    }

    #[test]
    fn a_failed_merge_park_offers_try_again_and_drop_branch() {
        let question = "The merge of branch api failed: Automatic merge failed";
        assert!(is_merge_failed_park(question));
        assert!(!is_merge_failed_park(REFUSAL));
        let p = recognise(question, None).unwrap();
        let mut choices: Vec<Choice> = serde_json::from_value(p["choices"].clone()).unwrap();
        let labels: Vec<&str> = choices.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(labels, ["Try again", "Drop branch"]);
        choices.iter_mut().for_each(|c| c.answer = None);
        restore_answers(&mut choices);
        assert_eq!(choices[0].answer.as_deref(), Some(RETRY_ANSWER));
        assert_eq!(choices[1].id, DROP_CHOICE);
        assert_eq!(choices[1].answer.as_deref(), Some(DROP_ANSWER));
    }

    #[tokio::test]
    async fn a_park_payload_without_a_run_has_no_links() {
        let pool = crate::testdb::fresh_pool().await;
        let json = fence_park_payload(&pool, "no-such-node", REFUSAL, &files())
            .await
            .expect("a fence park gets a payload");
        let value: Value = serde_json::from_str(&json).unwrap();
        assert_eq!(value["type"], "paths");
        assert_eq!(value["links"].as_array().unwrap().len(), 0);
        assert!(
            fence_park_payload(&pool, "n", "Other", &files())
                .await
                .is_none()
        );
    }
}
