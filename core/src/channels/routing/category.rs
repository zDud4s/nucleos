//! Which forum topic a feed kind belongs to. Pure: a name in, a category out.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Category {
    /// The home conversation: whatever waits for the owner. Never a topic.
    Geral,
    Trabalho,
    Verificacao,
    Limpeza,
    Falhas,
    Outros,
}

impl Category {
    /// The categories that can have a topic.
    pub const TOPICS: [Category; 5] = [
        Category::Trabalho,
        Category::Verificacao,
        Category::Limpeza,
        Category::Falhas,
        Category::Outros,
    ];

    /// The key under `channels/<id>.topics` and in `channel_topics.category`; Geral has none.
    pub fn key(self) -> Option<&'static str> {
        match self {
            Category::Geral => None,
            Category::Trabalho => Some("trabalho"),
            Category::Verificacao => Some("verificacao"),
            Category::Limpeza => Some("limpeza"),
            Category::Falhas => Some("falhas"),
            Category::Outros => Some("outros"),
        }
    }

    /// The canonical topic name: what a topic is created with and renamed to. Geral is the
    /// platform's own General and is never created nor renamed.
    pub fn name(self) -> &'static str {
        match self {
            Category::Geral => "General",
            Category::Trabalho => "Work",
            Category::Verificacao => "Verification",
            Category::Limpeza => "Cleanup",
            Category::Falhas => "Failures",
            Category::Outros => "Other",
        }
    }

    pub fn from_key(key: &str) -> Option<Category> {
        Category::TOPICS
            .into_iter()
            .find(|category| category.key() == Some(key))
    }
}

/// A closed list: a kind is Geral by being here, never by omission.
const GERAL_KINDS: [&str; 7] = [
    "tree_needs_owner",
    "judge_needs_owner",
    "capture_requested",
    "decision_triage_item",
    "account_needs_login",
    "account_pinned_blocked",
    "channel_topics_unavailable",
];

const VERIFICACAO_PREFIXES: [&str; 2] = ["verify_", "postgate_"];

const FALHAS_SUFFIXES: [&str; 7] = [
    "_failed",
    "_refused",
    "_red",
    "_stalled",
    "_corrupt",
    "_invalid",
    "_rate_limited",
];

/// Failures that carry none of the suffixes.
const FALHAS_KINDS: [&str; 1] = ["run_failed_final"];

const LIMPEZA_PREFIXES: [&str; 3] = ["worktree_", "branch_gc", "discarded_refs_pruned"];

/// `run_` would claim these for Trabalho.
const OUTROS_PREFIXES: [&str; 1] = ["run_stopped_"];

const TRABALHO_PREFIXES: [&str; 10] = [
    "work_tree_",
    "node_",
    "job_",
    "run_",
    "council_",
    "vcs_",
    "integration_step",
    "command_finished",
    "judge_",
    "schedule_",
];

/// Work that matches none of the prefixes.
const TRABALHO_KINDS: [&str; 1] = ["promotion_ready"];

/// The first rule that matches wins: Geral, Verificacao, Falhas, Limpeza, Trabalho, Outros.
pub fn category_of(kind: &str) -> Category {
    let starts = |prefixes: &[&str]| prefixes.iter().any(|prefix| kind.starts_with(prefix));
    if GERAL_KINDS.contains(&kind) {
        Category::Geral
    } else if starts(&VERIFICACAO_PREFIXES) {
        Category::Verificacao
    } else if FALHAS_KINDS.contains(&kind)
        || FALHAS_SUFFIXES.iter().any(|suffix| kind.ends_with(suffix))
    {
        Category::Falhas
    } else if starts(&LIMPEZA_PREFIXES) {
        Category::Limpeza
    } else if starts(&OUTROS_PREFIXES) {
        Category::Outros
    } else if TRABALHO_KINDS.contains(&kind) || starts(&TRABALHO_PREFIXES) {
        Category::Trabalho
    } else {
        Category::Outros
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_kind_has_its_category() {
        let table: [(Category, &[&str]); 6] = [
            (Category::Geral, &GERAL_KINDS),
            (
                Category::Trabalho,
                &[
                    "work_tree_parked",
                    "work_tree_auto_resolve",
                    "work_tree_auto_default",
                    "work_tree_descent",
                    "work_tree_context_fit",
                    "work_tree_relaunch_skipped",
                    "node_done",
                    "job_started",
                    "job_cancelled",
                    "job_interrupted",
                    "job_done",
                    "run_launched_unclassified",
                    "run_interrupted",
                    "run_parked",
                    "run_retry",
                    "run_completed",
                    "run_on_api_key",
                    "run_on_subscription",
                    "integration_step",
                    "command_finished",
                    "council_started",
                    "council_stage",
                    "council_finished",
                    "vcs_request_opened",
                    "vcs_resolution_started",
                    "judge_demoted",
                    "judge_resolve_demoted",
                    "judge_correction_started",
                    "promotion_ready",
                ],
            ),
            (
                Category::Verificacao,
                &["verify_wake_refused", "postgate_red", "postgate_held"],
            ),
            (
                Category::Limpeza,
                &[
                    "worktree_removed",
                    "worktree_released",
                    "worktree_branch_kept",
                    "branch_gc",
                    "discarded_refs_pruned",
                ],
            ),
            (
                Category::Falhas,
                &[
                    "job_failed",
                    "run_failed_final",
                    "worktree_gate_failed",
                    "worktree_gc_failed",
                    "session_wake_failed",
                    "land_resolution_failed",
                    "email_triage_failed",
                    "backup_failed",
                    "proposal_record_failed",
                    "work_tree_corrupt",
                    "work_tree_root_start_failed",
                    "schedule_rule_invalid",
                    "run_auth_refused",
                    "run_rate_limited",
                ],
            ),
            (
                Category::Outros,
                &[
                    "account_limit_hit",
                    "account_unpinned",
                    "account_limit_wait",
                    "automation_firing",
                    "capture_digest",
                    "email_digest",
                    "backup_taken",
                    "quota_warning",
                    "quota_blind",
                    "token_efficiency",
                    "project_onboarded",
                    "workflow_seeded",
                    "config_migrated",
                    "secret_rotated",
                    "spec_backlog",
                    "spec_audit_unavailable",
                    "spec_tree_superseded",
                    "team_action",
                    "summary",
                    "direct_write_bypass",
                    "direct_write_violation",
                    "claude_run_limit",
                    "action_authorized",
                    "run_stopped_probing",
                    "run_stopped_by_judge",
                    "health_breach_intent",
                    "kill_switch",
                    "a_kind_nobody_wrote_yet",
                ],
            ),
        ];
        for (expected, kinds) in table {
            for kind in kinds {
                assert_eq!(category_of(kind), expected, "{kind}");
            }
        }
    }

    #[test]
    fn every_topic_category_round_trips_through_its_key() {
        for category in Category::TOPICS {
            assert_eq!(category.key().and_then(Category::from_key), Some(category));
        }
        assert_eq!(Category::Geral.key(), None);
        assert_eq!(Category::from_key("geral"), None);
    }

    #[test]
    fn topic_names_are_english() {
        let names: Vec<&str> = Category::TOPICS.into_iter().map(Category::name).collect();
        assert_eq!(
            names,
            ["Work", "Verification", "Cleanup", "Failures", "Other"]
        );
        assert_eq!(Category::Geral.name(), "General");
    }
}
