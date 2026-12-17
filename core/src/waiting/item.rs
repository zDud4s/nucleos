//! The `WaitingItem` contract (`GET /waiting/items` payload, envelope `{v:1, items}`).
//!
//! One item per thing that waits on the owner. Text fields are plain text: inline code is marked
//! with backticks and never with HTML.

use serde::{Deserialize, Serialize};

/// Envelope version of the payload.
pub const WAITING_ITEMS_VERSION: u32 = 1;

/// Response envelope: `{v:1, items}`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitingItems {
    pub v: u32,
    pub items: Vec<WaitingItem>,
}

impl WaitingItems {
    pub fn new(items: Vec<WaitingItem>) -> Self {
        Self {
            v: WAITING_ITEMS_VERSION,
            items,
        }
    }
}

/// What kind of thing is waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemType {
    GateRed,
    Paths,
    Push,
    Question,
    Email,
    Login,
    Merge,
    Contacts,
    Exclusion,
    Approval,
    Other,
}

/// Top-level grouping of the inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Category {
    Decisions,
    Approvals,
    Other,
}

/// The source queue the item was read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Queue {
    #[serde(rename = "decisions")]
    Decisions,
    #[serde(rename = "approvals")]
    Approvals,
    #[serde(rename = "teamActions")]
    TeamActions,
    #[serde(rename = "recruits")]
    Recruits,
    #[serde(rename = "git")]
    Git,
    #[serde(rename = "wheel")]
    Wheel,
    #[serde(rename = "merges")]
    Merges,
    #[serde(rename = "exclusions")]
    Exclusions,
}

/// Project group. A `null` group on the item means "No project".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Group {
    pub key: String,
    pub label: String,
}

/// Where a link or source reference leads inside the app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LinkTarget {
    /// App route, always starts with `/`.
    pub route: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub search: Option<serde_json::Map<String, serde_json::Value>>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Link {
    pub label: String,
    pub target: LinkTarget,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Impact {
    pub text: String,
    /// True when the wait blocks other work.
    pub blocks: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeRef {
    pub tree_id: String,
    pub node_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunRef {
    pub id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    Affirm,
    Neutral,
}

/// One button the owner can press. At most 2 per item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub id: String,
    pub label: String,
    /// Past tense shown once handled ("Pushed").
    pub past: String,
    /// What pressing it does, shown before the press.
    pub consequence: String,
    pub tone: Tone,
    #[serde(default)]
    pub is_proposal: bool,
    /// Free-text answer sent with the choice. Never serialised.
    #[serde(skip)]
    pub answer: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProposalSource {
    pub label: String,
    pub target: LinkTarget,
}

/// The system's proposed choice, with the rule it follows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Proposal {
    pub choice_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<ProposalSource>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Mark {
    Fail,
    Add,
    Remove,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListRow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mark: Option<Mark>,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    /// Render the note below the text instead of beside it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub below: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub add: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub del: Option<String>,
}

/// Row of a `files` or `commits` block. For commits `note` is the hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileRow {
    pub text: String,
    pub add: String,
    pub del: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sign {
    #[serde(rename = "+")]
    Plus,
    /// Unicode minus (U+2212), as in the prototype.
    #[serde(rename = "−")]
    Minus,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Point {
    pub sign: Sign,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TradeoffCol {
    pub name: String,
    pub points: Vec<Point>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompareRow {
    pub k: String,
    pub a: String,
    pub b: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FactRow {
    pub k: String,
    pub v: String,
}

/// Evidence block, tagged on `kind`. Clients must tolerate unknown kinds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Evidence {
    List {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        rows: Vec<ListRow>,
    },
    Files {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        rows: Vec<FileRow>,
    },
    Commits {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
        rows: Vec<FileRow>,
    },
    Tradeoffs {
        cols: Vec<TradeoffCol>,
    },
    Compare {
        names: [String; 2],
        tags: [String; 2],
        rows: Vec<CompareRow>,
    },
    Facts {
        rows: Vec<FactRow>,
    },
}

/// Evidence kinds this version knows.
pub const KNOWN_EVIDENCE_KINDS: [&str; 6] =
    ["list", "files", "commits", "tradeoffs", "compare", "facts"];

/// One thing that waits on the owner.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WaitingItem {
    /// Namespaced id: `dec:`, `prop:`, `vcs:`, `wheel:`, `merge:`, `excl:`, `team:`, `recruit:`.
    pub id: String,
    #[serde(rename = "type")]
    pub item_type: ItemType,
    pub type_label: String,
    pub category: Category,
    pub queue: Queue,
    pub group: Option<Group>,
    pub project: String,
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub node: Option<NodeRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<RunRef>,
    /// RFC 3339.
    pub created_at: String,
    pub title: String,
    pub summary: String,
    pub question: String,
    pub cause: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub impact: Option<Impact>,
    /// Shown for information only; no decision needed.
    #[serde(default)]
    pub informational: bool,
    pub evidence: Vec<Evidence>,
    /// At most 2.
    pub choices: Vec<Choice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<Proposal>,
    /// The owner may reply with free text.
    pub answerable: bool,
    /// Required (non-empty) when `answerable`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_consequence: Option<String>,
    pub reopenable: bool,
    pub links: Vec<Link>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    const FIXTURE: &str = include_str!("fixtures/items.json");

    fn load() -> WaitingItems {
        serde_json::from_str(FIXTURE).expect("fixture matches the contract")
    }

    fn strings(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::String(s) => out.push(s.clone()),
            Value::Array(a) => a.iter().for_each(|x| strings(x, out)),
            Value::Object(m) => m.values().for_each(|x| strings(x, out)),
            _ => {}
        }
    }

    #[test]
    fn fixture_has_the_nine_prototype_items() {
        let env = load();
        assert_eq!(env.v, WAITING_ITEMS_VERSION);
        assert_eq!(env.items.len(), 9);
    }

    #[test]
    fn fixture_ids_are_unique_and_namespaced() {
        let env = load();
        let prefixes = [
            "dec:", "prop:", "vcs:", "wheel:", "merge:", "excl:", "team:", "recruit:",
        ];
        let mut seen = std::collections::HashSet::new();
        for it in &env.items {
            assert!(seen.insert(it.id.clone()), "duplicate id {}", it.id);
            assert!(
                prefixes.iter().any(|p| it.id.starts_with(p)),
                "id {} has no known namespace",
                it.id
            );
        }
    }

    #[test]
    fn fixture_satisfies_the_invariants() {
        for it in &load().items {
            let id = &it.id;
            assert!(it.choices.len() <= 2, "{id}: more than 2 choices");

            let mut ids = std::collections::HashSet::new();
            for c in &it.choices {
                assert!(ids.insert(c.id.as_str()), "{id}: duplicate choice id");
                assert!(c.answer.is_none(), "{id}: answer must not come from JSON");
            }

            if let Some(p) = &it.proposal {
                assert!(
                    ids.contains(p.choice_id.as_str()),
                    "{id}: proposal points to a missing choice"
                );
                if let Some(src) = &p.source {
                    assert!(src.target.route.starts_with('/'), "{id}: proposal route");
                }
            }
            for c in it.choices.iter().filter(|c| c.is_proposal) {
                assert_eq!(
                    it.proposal.as_ref().map(|p| p.choice_id.as_str()),
                    Some(c.id.as_str()),
                    "{id}: is_proposal choice is not the proposal"
                );
            }

            if it.answerable {
                assert!(
                    it.answer_consequence
                        .as_deref()
                        .is_some_and(|s| !s.trim().is_empty()),
                    "{id}: answerable without answer_consequence"
                );
            }

            for l in &it.links {
                assert!(l.target.route.starts_with('/'), "{id}: link route");
            }

            chrono::DateTime::parse_from_rfc3339(&it.created_at)
                .unwrap_or_else(|e| panic!("{id}: created_at is not RFC 3339: {e}"));
        }
    }

    #[test]
    fn fixture_text_has_no_html() {
        let raw: Value = serde_json::from_str(FIXTURE).unwrap();
        let mut all = Vec::new();
        strings(&raw, &mut all);
        for s in all {
            assert!(!s.contains('<') && !s.contains('>'), "HTML in text: {s}");
        }
    }

    #[test]
    fn fixture_evidence_kinds_are_known() {
        let raw: Value = serde_json::from_str(FIXTURE).unwrap();
        for it in raw["items"].as_array().unwrap() {
            for ev in it["evidence"].as_array().unwrap() {
                let kind = ev["kind"].as_str().expect("evidence kind");
                assert!(KNOWN_EVIDENCE_KINDS.contains(&kind), "unknown kind {kind}");
            }
        }
    }

    #[test]
    fn roundtrip_is_stable_and_skips_answer() {
        let mut env = load();
        env.items[0].choices[0].answer = Some("secret".into());
        let json = serde_json::to_string(&env).unwrap();
        assert!(!json.contains("secret"));
        assert!(!json.contains("\"answer\""));
        let back: WaitingItems = serde_json::from_str(&json).unwrap();
        env.items[0].choices[0].answer = None;
        assert_eq!(back, env);
    }

    #[test]
    fn team_actions_queue_uses_camel_case() {
        assert_eq!(
            serde_json::to_string(&Queue::TeamActions).unwrap(),
            "\"teamActions\""
        );
    }
}
