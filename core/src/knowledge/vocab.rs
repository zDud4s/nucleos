//! The silver vocabulary: what a decision row is called, who may write one, which states it can be in.
//!
//! Constants and no CHECK, the house rule of `0143_knowledge.sql:11-16`: every `parse` returns
//! `Option`, and a reader `filter_map`s it, so a value this binary does not know is an INVISIBLE row
//! and never a counted one.

use super::Known;

/// The sub-type of a `semantic` decision row (`kind` column).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DecisionKind {
    Decision,
    Constraint,
    Preference,
    RejectedAlternative,
}

impl DecisionKind {
    pub const ALL: [DecisionKind; 4] = [
        DecisionKind::Decision,
        DecisionKind::Constraint,
        DecisionKind::Preference,
        DecisionKind::RejectedAlternative,
    ];

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "decision" => Some(DecisionKind::Decision),
            "constraint" => Some(DecisionKind::Constraint),
            "preference" => Some(DecisionKind::Preference),
            "rejected-alternative" => Some(DecisionKind::RejectedAlternative),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            DecisionKind::Decision => "decision",
            DecisionKind::Constraint => "constraint",
            DecisionKind::Preference => "preference",
            DecisionKind::RejectedAlternative => "rejected-alternative",
        }
    }
}

/// The rows whose `kind` is one of the decision kinds; any other row is left out, never counted.
pub fn decision_rows(rows: Vec<Known>) -> Vec<(DecisionKind, Known)> {
    rows.into_iter()
        .filter_map(|row| Some((DecisionKind::parse(&row.kind)?, row)))
        .collect()
}

/// Who knocked at the door. Closed in F1: `owner | run | consolidator | distiller`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    Owner,
    Run,
    Consolidator,
    Distiller,
}

impl Source {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "owner" => Some(Source::Owner),
            "run" => Some(Source::Run),
            "consolidator" => Some(Source::Consolidator),
            "distiller" => Some(Source::Distiller),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Source::Owner => "owner",
            Source::Run => "run",
            Source::Consolidator => "consolidator",
            Source::Distiller => "distiller",
        }
    }
}

/// The `generator` of a row distilled from a spec: `source = 'distiller'` and this, not a fifth source.
pub const GENERATOR_SPEC: &str = "spec";

/// Awaiting the owner because an anchor or a revalidation could not settle (G2, §5.4).
pub const STATUS_NEEDS_REVIEW: &str = "needs_review";
/// Confirmed by a verifier, never by a person: delivered only as "not confirmed" (G3).
pub const STATUS_VERIFIED_PENDING: &str = "verified_pending";
/// A procedural row that points at code and is read by path.
pub const STATUS_ANCHORED: &str = "anchored";
/// Replaced by a newer row; stays in the store and the archive view.
pub const STATUS_SUPERSEDED: &str = "superseded";

/// The statuses a row has when it is over: refused, lapsed, taken back, replaced or filed away.
pub const ENDED_STATUSES: [&str; 6] = [
    "rejected",
    "expired",
    "reverted",
    STATUS_SUPERSEDED,
    "archived",
    "closed",
];

/// THE live rule, as SQL over a `knowledge` row: every status not in [`ENDED_STATUSES`]. The column
/// is unqualified, so it reads as `{LIVE_STATUS_SQL}` or `k.{LIVE_STATUS_SQL}`. It is the rule of
/// `themes::member_states`.
pub const LIVE_STATUS_SQL: &str =
    "status NOT IN ('rejected', 'expired', 'reverted', 'superseded', 'archived', 'closed')";

/// [`LIVE_STATUS_SQL`] for a row already read.
pub fn is_live(status: &str) -> bool {
    !ENDED_STATUSES.contains(&status)
}

/// The statuses the owner decides on from the queue.
pub const OWNER_QUEUE_STATUSES: [&str; 2] = [STATUS_NEEDS_REVIEW, STATUS_VERIFIED_PENDING];

/// `approval` column: who vouches for the row. NULL on every row older than F1.
pub const APPROVAL_OWNER: &str = "owner";
pub const APPROVAL_VERIFIED: &str = "verified";

/// Where a project keeps its gold area docs (`docs.gold`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocsGold {
    Git,
    Local,
}

impl DocsGold {
    pub const KEY: &'static str = "docs.gold";
    /// `local` is the safe default: nothing reaches the repository unless the project opts in.
    pub const DEFAULT: DocsGold = DocsGold::Local;

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "git" => Some(DocsGold::Git),
            "local" => Some(DocsGold::Local),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            DocsGold::Git => "git",
            DocsGold::Local => "local",
        }
    }
}

/// The settings of spec §5-§9 and their defaults, as `(key, default)`. An unset key reads as its
/// default; an unparsable value reads as unset.
pub const SETTINGS: [(&str, &str); 12] = [
    (DocsGold::KEY, "local"),
    ("docs.gold_min_interval_hours", "6"),
    ("docs.gold_daily_llm_calls", "20"),
    // Empty: the central machine writes the gold unless a machine id is named here.
    ("docs.gold_writer_machine", ""),
    ("knowledge.verified_pending_enabled", "false"),
    ("knowledge.revalidate_max_calls_per_land", "3"),
    ("knowledge.revalidate_debounce_minutes", "30"),
    ("knowledge.sweep_batch", "50"),
    ("knowledge.candidate_fts_top", "20"),
    ("knowledge.candidate_max_compared", "30"),
    ("knowledge.anchored_max_per_path", "5"),
    ("knowledge.migrate_daily_llm_calls", "40"),
];

/// The default of `key`, if it is one of the silver settings.
pub fn setting_default(key: &str) -> Option<&'static str> {
    SETTINGS.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

#[cfg(test)]
mod live_rule_tests {
    use super::*;

    #[test]
    fn the_sql_live_rule_names_exactly_the_ended_statuses() {
        let quoted: Vec<String> = ENDED_STATUSES.iter().map(|s| format!("'{s}'")).collect();
        assert_eq!(
            LIVE_STATUS_SQL,
            format!("status NOT IN ({})", quoted.join(", "))
        );
        for status in ENDED_STATUSES {
            assert!(!is_live(status), "{status}");
        }
        for status in ["proposed", "active", "live", "observed", "anchored"] {
            assert!(is_live(status), "{status}");
        }
    }
}
