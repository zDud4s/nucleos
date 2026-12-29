//! The fixed model ladder for agent spawns: a pure classifier, the escalation step and the
//! source labels a spawn is recorded under. No IO; the hook endpoint and the spawn store build on it.
//! It also holds the floor under `plan` and `review` steps, which ranks models on that ladder.

use crate::models::route_advice::Choice;

/// A rung of the ladder, ordered cheapest to dearest.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Rung {
    Haiku,
    Sonnet,
    Opus,
}

impl Rung {
    pub fn as_alias(self) -> &'static str {
        match self {
            Rung::Haiku => "haiku",
            Rung::Sonnet => "sonnet",
            Rung::Opus => "opus",
        }
    }

    pub fn parse_alias(alias: &str) -> Option<Rung> {
        match alias {
            "haiku" => Some(Rung::Haiku),
            "sonnet" => Some(Rung::Sonnet),
            "opus" => Some(Rung::Opus),
            _ => None,
        }
    }

    fn up(self) -> Rung {
        match self {
            Rung::Haiku => Rung::Sonnet,
            Rung::Sonnet | Rung::Opus => Rung::Opus,
        }
    }
}

/// Where the model of a spawn came from; the value stored in `agent_spawns.source`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The call named a `model` itself; never rewritten.
    Explicit,
    /// The router answered with a model the ladder knows.
    Router,
    /// The router had no usable answer and the ladder chose.
    Ladder,
    /// No answer inside the hook's time ceiling; the spawn went through untouched.
    Failopen,
    /// A spawn the hook deliberately leaves alone (`wf-*` cockpits).
    Skipped,
}

pub const SOURCE_EXPLICIT: &str = "explicit";
pub const SOURCE_ROUTER: &str = "router";
pub const SOURCE_LADDER: &str = "ladder";
pub const SOURCE_FAILOPEN: &str = "failopen";
pub const SOURCE_SKIPPED: &str = "skipped";

impl Source {
    pub const ALL: [Source; 5] = [
        Source::Explicit,
        Source::Router,
        Source::Ladder,
        Source::Failopen,
        Source::Skipped,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Source::Explicit => SOURCE_EXPLICIT,
            Source::Router => SOURCE_ROUTER,
            Source::Ladder => SOURCE_LADDER,
            Source::Failopen => SOURCE_FAILOPEN,
            Source::Skipped => SOURCE_SKIPPED,
        }
    }

    pub fn parse(text: &str) -> Option<Source> {
        Source::ALL.into_iter().find(|s| s.as_str() == text)
    }
}

/// The model family named by a full model id, or `None` for anything the Agent tool would not accept.
pub fn rung_of_model_id(id: &str) -> Option<Rung> {
    let id = id.to_ascii_lowercase();
    if !id.starts_with("claude") {
        return None;
    }
    if id.contains("opus") {
        Some(Rung::Opus)
    } else if id.contains("sonnet") {
        Some(Rung::Sonnet)
    } else if id.contains("haiku") {
        Some(Rung::Haiku)
    } else {
        None
    }
}

// The floor under critical steps: a `plan` or `review` turn does not run below a configured tier
// unless something explicit says so. Precedence, strongest first: launch override / RoleMap, pin,
// this floor, router, the other `nucleos-models` settings, the runner's default. An explicit
// `plan_model` / `review_model` therefore launches as configured, even below the floor; the floor
// fills the unset case and bounds what the router may change.

/// The floor when `critical_floor_model` is unset.
pub const DEFAULT_FLOOR_MODEL: &str = "opus";

/// Whether `stage` is one the floor holds.
pub fn is_critical_stage(stage: &str) -> bool {
    matches!(stage, "plan" | "review")
}

/// Where a model sits, from an alias or a full Claude id, with `fable` above opus. `None` for
/// anything that cannot be ranked, every non-Claude model included.
pub(crate) fn tier(model: &str) -> Option<u8> {
    let name = model
        .split('[')
        .next()
        .unwrap_or(model)
        .to_ascii_lowercase();
    if name == "fable" || (name.starts_with("claude") && name.contains("fable")) {
        return Some(Rung::Opus as u8 + 1);
    }
    Rung::parse_alias(&name)
        .or_else(|| rung_of_model_id(&name))
        .map(|rung| rung as u8)
}

/// `model` when it is at or above `floor`, else `floor`. A model that cannot be ranked is not shown
/// to meet the floor.
pub fn at_least<'a>(model: &'a str, floor: &'a str) -> &'a str {
    match (tier(model), tier(floor)) {
        (Some(have), Some(need)) if have >= need => model,
        _ => floor,
    }
}

/// The model a Claude runner is built with for a critical stage. `explicit` wins as written. Unset,
/// the floor applies only where the runner's own model is below it (`None` keeps that model).
pub fn stage_model(explicit: Option<&str>, own: &str, floor: Option<&str>) -> Option<String> {
    if let Some(explicit) = explicit {
        return Some(explicit.to_owned());
    }
    let floor = floor.unwrap_or(DEFAULT_FLOOR_MODEL);
    (at_least(own, floor) != own).then(|| floor.to_owned())
}

/// What a critical stage launches once the router has answered. `configured` is the choice without
/// the router; `routed_default` is the model `routed` runs when it names none.
///
/// A change of model or runner stands only on a Claude model that meets the floor. Otherwise the
/// configured choice launches, unless the node's restriction excludes its runner
/// (`configured_allowed` false): then a choice running a Claude model is raised to the floor, and
/// any other is left as it is, never handed a Claude model. The model tells them apart: only Claude
/// aliases and ids have a tier.
pub fn hold_route(
    floor: Option<&str>,
    configured: Choice,
    routed: Choice,
    routed_default: &str,
    configured_allowed: bool,
) -> Choice {
    if routed.kind == configured.kind && routed.model == configured.model {
        return routed;
    }
    let floor = floor.unwrap_or(DEFAULT_FLOOR_MODEL);
    let model = routed.model.as_deref().unwrap_or(routed_default);
    if at_least(model, floor) == model {
        return routed;
    }
    if configured_allowed {
        return configured;
    }
    if tier(model).is_some() {
        return Choice {
            model: Some(floor.to_owned()),
            ..routed
        };
    }
    routed
}

/// Subagent types that only read and search.
const HAIKU_TYPES: &[&str] = &["Explore", "researcher"];

/// Read-only location and search words (whole words, lowercase).
const SEARCH_WORDS: &[&str] = &["find", "locate", "search", "list", "read", "grep", "lookup"];

/// Multi-word search phrases.
const SEARCH_PHRASES: &[&str] = &["where is", "which files"];

/// Git and housekeeping routine (whole words, lowercase).
const OPS_WORDS: &[&str] = &[
    "commit",
    "rebase",
    "merge",
    "cherry-pick",
    "cleanup",
    "prune",
    "worktree",
];

/// Words that mean the task changes code; they keep it off the cheap rung.
const WORK_WORDS: &[&str] = &[
    "implement",
    "fix",
    "write",
    "add",
    "refactor",
    "build",
    "create",
    "change",
    "update",
    "design",
    "debug",
];

fn words(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|c: char| !(c.is_alphanumeric() || c == '-'))
        .filter(|w| !w.is_empty())
        .map(str::to_owned)
        .collect()
}

/// The rung the ladder starts a spawn on. Never Opus: that comes from escalation or an explicit ask.
pub fn classify(subagent_type: &str, description: &str) -> Rung {
    let ws = words(description);
    let has = |list: &[&str]| ws.iter().any(|w| list.contains(&w.as_str()));
    if has(WORK_WORDS) {
        return Rung::Sonnet;
    }
    let lower = description.to_lowercase();
    if HAIKU_TYPES.contains(&subagent_type)
        || has(SEARCH_WORDS)
        || has(OPS_WORDS)
        || SEARCH_PHRASES.iter().any(|p| lower.contains(p))
    {
        Rung::Haiku
    } else {
        Rung::Sonnet
    }
}

/// One rung above the highest rung that already failed, capped at Opus, never below `base`.
pub fn escalate(base: Rung, failed: &[Rung]) -> Rung {
    match failed.iter().max() {
        Some(&top) => top.up().max(base),
        None => base,
    }
}

/// The first `max` characters of `text`, cut on a character boundary.
pub fn head_chars(text: &str, max: usize) -> &str {
    match text.char_indices().nth(max) {
        Some((idx, _)) => &text[..idx],
        None => text,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::route_advice::RunnerKind;

    fn choice(kind: RunnerKind, model: Option<&str>) -> Choice {
        Choice {
            kind,
            model: model.map(str::to_owned),
            effort: None,
        }
    }

    #[test]
    fn an_unset_stage_model_takes_the_floor_only_above_the_runners_own() {
        assert_eq!(
            stage_model(None, "claude-sonnet-5", None).as_deref(),
            Some("opus")
        );
        assert_eq!(stage_model(None, "claude-opus-4-8", None), None);
        assert_eq!(stage_model(None, "claude-fable-5", None), None);
        assert_eq!(stage_model(None, "opus[1m]", None), None);
        assert_eq!(stage_model(None, "claude-sonnet-5", Some("sonnet")), None);
    }

    #[test]
    fn an_explicit_stage_model_wins_even_below_the_floor() {
        assert_eq!(
            stage_model(Some("claude-haiku-4-5"), "claude-sonnet-5", None).as_deref(),
            Some("claude-haiku-4-5")
        );
    }

    #[test]
    fn another_runner_is_never_handed_a_claude_model() {
        let configured = choice(RunnerKind::Codex, None);
        let routed = choice(RunnerKind::Codex, Some("gpt-5.6-terra"));
        assert_eq!(
            hold_route(None, configured.clone(), routed.clone(), "unused", true),
            configured
        );
        assert_eq!(
            hold_route(None, configured, routed.clone(), "unused", false),
            routed
        );
    }

    #[test]
    fn a_restricted_claude_choice_is_raised_to_the_floor() {
        let held = hold_route(
            None,
            choice(RunnerKind::Codex, None),
            choice(RunnerKind::Claude, Some("claude-haiku-4-5")),
            "unused",
            false,
        );
        assert_eq!(held, choice(RunnerKind::Claude, Some("opus")));
    }

    #[test]
    fn explore_and_search_descriptions_are_haiku() {
        assert_eq!(classify("Explore", "find where X is defined"), Rung::Haiku);
        assert_eq!(classify("worker", "locate the retry code"), Rung::Haiku);
        assert_eq!(classify("worker", "Where is the config read"), Rung::Haiku);
    }

    #[test]
    fn git_ops_descriptions_are_haiku() {
        assert_eq!(
            classify("worker", "rebase and merge the branch"),
            Rung::Haiku
        );
        assert_eq!(
            classify("worker", "Prune stale worktree entries"),
            Rung::Haiku
        );
    }

    #[test]
    fn implementation_work_is_sonnet() {
        assert_eq!(
            classify("coder", "implement the retry in resolve"),
            Rung::Sonnet
        );
        assert_eq!(classify("worker", "find the bug and fix it"), Rung::Sonnet);
    }

    #[test]
    fn a_keyword_inside_a_longer_word_does_not_match() {
        assert_eq!(classify("zzz", "already threaded"), Rung::Sonnet);
    }

    #[test]
    fn an_unknown_type_with_no_keyword_is_sonnet() {
        assert_eq!(classify("zzz", ""), Rung::Sonnet);
    }

    #[test]
    fn the_ladder_never_picks_opus_on_its_own() {
        for ty in [
            "Explore",
            "researcher",
            "worker",
            "coder",
            "wf-reviewer",
            "zzz",
            "",
        ] {
            for d in [
                "",
                "find x",
                "rebase",
                "implement y",
                "review the design",
                "ünïcode ✓",
            ] {
                assert_ne!(classify(ty, d), Rung::Opus, "{ty}/{d}");
            }
        }
    }

    #[test]
    fn escalate_steps_one_rung_and_caps_at_opus() {
        assert_eq!(escalate(Rung::Haiku, &[Rung::Haiku]), Rung::Sonnet);
        assert_eq!(escalate(Rung::Sonnet, &[Rung::Sonnet]), Rung::Opus);
        assert_eq!(
            escalate(Rung::Sonnet, &[Rung::Sonnet, Rung::Opus]),
            Rung::Opus
        );
        assert_eq!(escalate(Rung::Sonnet, &[]), Rung::Sonnet);
    }

    #[test]
    fn escalate_never_goes_below_the_base() {
        assert_eq!(escalate(Rung::Sonnet, &[Rung::Haiku]), Rung::Sonnet);
    }

    #[test]
    fn rung_of_model_id_maps_families_and_refuses_strangers() {
        assert_eq!(rung_of_model_id("claude-sonnet-5"), Some(Rung::Sonnet));
        assert_eq!(rung_of_model_id("claude-opus-5-5"), Some(Rung::Opus));
        assert_eq!(rung_of_model_id("claude-haiku-5-5"), Some(Rung::Haiku));
        assert_eq!(rung_of_model_id("gpt-5"), None);
        assert_eq!(rung_of_model_id("fable"), None);
        assert_eq!(rung_of_model_id(""), None);
    }

    #[test]
    fn aliases_round_trip() {
        for r in [Rung::Haiku, Rung::Sonnet, Rung::Opus] {
            assert_eq!(Rung::parse_alias(r.as_alias()), Some(r));
        }
        assert_eq!(Rung::parse_alias("Opus"), None);
    }

    #[test]
    fn head_chars_cuts_on_a_char_boundary() {
        assert_eq!(head_chars(&"é".repeat(10), 3).chars().count(), 3);
        assert_eq!(head_chars("abc", 10), "abc");
        assert_eq!(head_chars("abc", 0), "");
        assert_eq!(head_chars("", 4), "");
    }

    #[test]
    fn the_source_values_are_the_recorded_five() {
        let all: Vec<&str> = Source::ALL.iter().map(|s| s.as_str()).collect();
        assert_eq!(all, ["explicit", "router", "ladder", "failopen", "skipped"]);
        for s in Source::ALL {
            assert_eq!(Source::parse(s.as_str()), Some(s));
        }
        assert_eq!(Source::parse("other"), None);
    }
}
