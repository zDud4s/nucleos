//! What keeps the shared context worth reading: the topic vocabulary, repeated facts, and text that
//! only means something on the machine that wrote it.

use std::collections::HashSet;

use super::entries::{Entry, EntryKind};
use super::legacy::normalize;

/// The longest memory fact, in characters. A fact is one line somebody reads among many.
pub const MAX_MEMORY_CHARS: usize = 400;

/// The tags of the `## Topic vocabulary` block of a `memory.md` (canonical and legacy fences).
/// Empty when the file declares none: then any topic is accepted.
pub fn vocabulary(memory_md: &str) -> Vec<String> {
    let mut tags = Vec::new();
    let mut inside = false;
    let mut fenced = false;
    for line in memory_md.lines().map(str::trim) {
        if line.starts_with("## ") {
            inside = line.eq_ignore_ascii_case("## topic vocabulary");
            fenced = false;
        } else if inside && line.starts_with("```") {
            fenced = !fenced;
        } else if inside && fenced && line != "(none)" {
            tags.extend(line.split_whitespace().map(str::to_owned));
        }
    }
    tags
}

/// What an entry says, without when: two machines that learn one fact write it on different days.
fn meaning(kind: EntryKind, topic: &str, body: &str) -> (String, String) {
    let fold = |s: &str| normalize(s).trim_end_matches('.').to_lowercase();
    match kind {
        EntryKind::Memory => (fold(topic), fold(body)),
        EntryKind::Decision => {
            let undated: Vec<&str> = body.lines().filter(|l| !l.starts_with("- Date:")).collect();
            (String::new(), fold(&undated.join("\n")))
        }
    }
}

/// The live entry that already says this, if any.
pub fn already_said<'a>(
    live: &'a [Entry],
    kind: EntryKind,
    topic: &str,
    body: &str,
) -> Option<&'a Entry> {
    let wanted = meaning(kind, topic, body);
    live.iter()
        .find(|e| meaning(kind, &e.topic, &e.body) == wanted)
}

/// `live` with every repeated fact shown once, the oldest kept. Only for the generated files: the
/// log and `context_list` keep every entry, so each can still be superseded.
pub fn distinct(live: Vec<Entry>) -> Vec<Entry> {
    let mut seen = HashSet::new();
    live.into_iter()
        .filter(|e| seen.insert(meaning(e.kind, &e.topic, &e.body)))
        .collect()
}

/// Whether the text names somebody's home folder, which is wrong on every other machine and tells
/// them the user's name.
pub fn names_a_home(text: &str) -> bool {
    let text = text.replace('\\', "/").replace("//", "/");
    text.contains("/Users/") || text.contains("/home/") || text.to_lowercase().contains(":/users/")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: &str, kind: EntryKind, topic: &str, body: &str) -> Entry {
        Entry {
            entry_id: id.into(),
            project_id: "p".into(),
            kind,
            origin_machine_id: "m".into(),
            topic: topic.into(),
            body: body.into(),
            supersedes: Vec::new(),
            created_at: "2026-12-31T00:00:00.000Z".into(),
        }
    }

    #[test]
    fn the_vocabulary_is_both_fences_of_its_own_block_only() {
        let text = "# M\n\n```\nnot these\n```\n## Topic vocabulary\n\n```\nbuild tests\n```\n\n\
                    ```\n(none)\n```\n\n## Entries\n- 2026-01-01 [x] y\n";
        assert_eq!(vocabulary(text), ["build", "tests"]);
        assert!(vocabulary("# M\n\n## Entries\n").is_empty());
    }

    #[test]
    fn a_fact_repeated_on_two_machines_is_shown_once() {
        let live = vec![
            entry("1", EntryKind::Memory, "db", "Uses SQLite."),
            entry("2", EntryKind::Memory, "db", "uses  sqlite"),
            entry("3", EntryKind::Memory, "tests", "uses sqlite"),
        ];
        assert_eq!(
            already_said(&live, EntryKind::Memory, "db", "uses sqlite").map(|e| &*e.entry_id),
            Some("1")
        );
        let ids: Vec<String> = distinct(live).into_iter().map(|e| e.entry_id).collect();
        assert_eq!(ids, ["1", "3"]);
    }

    #[test]
    fn a_decision_is_compared_without_its_date() {
        let a = "- Date: 2026-01-01\n- Decision: x\n- Why: y";
        let b = "- Date: 2026-02-02\n- Decision: x\n- Why: y";
        let live = vec![entry("1", EntryKind::Decision, "", a)];
        assert!(already_said(&live, EntryKind::Decision, "", b).is_some());
        let other = b.replace("- Why: y", "- Why: z");
        assert!(already_said(&live, EntryKind::Decision, "", &other).is_none());
    }

    #[test]
    fn home_paths_are_recognised_and_api_routes_are_not() {
        for text in [
            r"see C:\Users\ana\app",
            "c:/users/ana",
            "/home/ana/x",
            "/Users/ana/x",
        ] {
            assert!(names_a_home(text), "{text}");
        }
        assert!(!names_a_home("GET /users/:id returns 404"));
        assert!(!names_a_home("src/http/users.rs"));
    }
}
