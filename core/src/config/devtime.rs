//! Developer-time configuration and validation.

use super::*;

/// The devtime ingestion's settings.
///
/// Derives `PartialEq` and not `Eq`, because the amber rate is an `f64`.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimeConfig {
    pub enabled: bool,
    /// Seconds between two ingestion cycles.
    pub cycle_seconds: u64,
    /// Minutes of silence after which a session counts as idle.
    pub idle_minutes: u64,
    /// Where the transcripts live. Empty means `<home>/.claude/projects`.
    pub projects_dir: String,
    /// The share of unparseable lines above which the ingest health goes amber.
    pub parse_failure_amber_rate: f64,
    /// Fewer lines than this and the rate above is not judged.
    pub parse_failure_min_lines: u64,
    /// Sessions whose last activity is older than this many days are deleted, with their turns,
    /// messages, attempts, spans, markers and session-scoped findings. 0 keeps everything. File
    /// offsets, the shadow history and cross-session findings are never pruned.
    pub retention_days: u32,
    /// The rule engine's vocabularies and thresholds (sub-project 2).
    pub rules: DevtimeRulesConfig,
    /// The automatic actions' thresholds (phase 2, shadow mode first).
    pub actions: DevtimeActionsConfig,
    /// The context-fit thresholds.
    pub context_fit: DevtimeContextFitConfig,
}

impl Default for DevtimeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            cycle_seconds: 60,
            idle_minutes: 15,
            projects_dir: String::new(),
            parse_failure_amber_rate: 0.02,
            parse_failure_min_lines: 200,
            retention_days: 180,
            rules: DevtimeRulesConfig::default(),
            actions: DevtimeActionsConfig::default(),
            context_fit: DevtimeContextFitConfig::default(),
        }
    }
}

/// The parser's closed error-class vocabulary as `devtime.yaml` may name it in
/// `rules.vocab.error_signatures`. It lists the same nine tokens as `devtime_parse::ERROR_CLASSES`
/// (the parser's own const gains `wrong_shell` with parser v2), and a parser test holds the two equal:
/// this module must not import the parser, so the list is stated twice and checked once.
pub const RULES_ERROR_CLASSES: [&str; 9] = [
    "exit_nonzero",
    "exit_75",
    "timeout",
    "interrupted",
    "permission_denied",
    "hook_block",
    "edit_not_found",
    "wrong_shell",
    "tool_error",
];

pub(super) fn owned(items: &[&str]) -> Vec<String> {
    items.iter().map(|item| (*item).to_string()).collect()
}

/// The rule engine's whole configuration: every threshold, program list and vocabulary a rule reads.
/// Rule code holds no such literal, so a partial file at any nesting level is valid and
/// every field has the default the spec states.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimeRulesConfig {
    pub enabled: bool,
    /// Backlog cap per cycle after a `rules_version` change; sessions touched this cycle always run.
    pub sessions_per_cycle: u32,
    pub commands: DevtimeCommandsConfig,
    pub roles: DevtimeRolesConfig,
    pub vocab: DevtimeVocabConfig,
    pub thresholds: DevtimeThresholdsConfig,
    pub paths: DevtimePathsConfig,
    pub precision: DevtimePrecisionConfig,
    pub unexplained: DevtimeUnexplainedConfig,
    pub adapters: DevtimeAdaptersConfig,
}

impl Default for DevtimeRulesConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            sessions_per_cycle: 200,
            commands: DevtimeCommandsConfig::default(),
            roles: DevtimeRolesConfig::default(),
            vocab: DevtimeVocabConfig::default(),
            thresholds: DevtimeThresholdsConfig::default(),
            paths: DevtimePathsConfig::default(),
            precision: DevtimePrecisionConfig::default(),
            unexplained: DevtimeUnexplainedConfig::default(),
            adapters: DevtimeAdaptersConfig::default(),
        }
    }
}

/// Which programs count as a test, a build, a lint, a mutation, a sleep, a commit or a revert, and
/// which tool names are shell, edit, read or search tools.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimeCommandsConfig {
    pub test: Vec<String>,
    pub build: Vec<String>,
    pub lint: Vec<String>,
    pub mutating: Vec<String>,
    pub sleep: Vec<String>,
    pub commit: Vec<String>,
    pub revert_with_paths: Vec<String>,
    pub revert_pathless: Vec<String>,
    /// First words that run a script rather than name a program (`bash scripts/gates.sh`).
    pub interpreters: Vec<String>,
    pub shell_tools: Vec<String>,
    pub edit_tools: Vec<String>,
    pub read_tools: Vec<String>,
    pub search_tools: Vec<String>,
    /// Project id to extra programs, appended to the base lists above.
    pub per_project: BTreeMap<String, DevtimeProjectCommands>,
}

impl Default for DevtimeCommandsConfig {
    fn default() -> Self {
        Self {
            test: owned(&[
                "cargo test",
                "go test",
                "npm test",
                "npx vitest",
                "npx jest",
                "pytest",
                "dotnet test",
                "make test",
            ]),
            build: owned(&[
                "cargo build",
                "cargo check",
                "go build",
                "go vet",
                "npx tsc",
                "mvn",
                "gradle",
                "dotnet build",
                "make",
            ]),
            lint: owned(&["cargo fmt", "cargo clippy", "npx eslint", "gofmt"]),
            mutating: owned(&[
                "cargo fmt",
                "gofmt",
                "git checkout",
                "git restore",
                "git stash",
                "git reset",
                "git apply",
                "git merge",
                "git rebase",
                "git pull",
                "sed",
                "patch",
            ]),
            sleep: owned(&["sleep", "Start-Sleep", "timeout"]),
            commit: owned(&["git commit"]),
            revert_with_paths: owned(&["git checkout", "git restore"]),
            revert_pathless: owned(&["git reset", "git stash"]),
            interpreters: owned(&[
                "bash",
                "sh",
                "python",
                "python3",
                "node",
                "pwsh",
                "powershell",
            ]),
            shell_tools: owned(&["Bash", "PowerShell"]),
            edit_tools: owned(&["Edit", "Write", "MultiEdit", "NotebookEdit"]),
            read_tools: owned(&["Read"]),
            search_tools: owned(&["Grep", "Glob"]),
            per_project: BTreeMap::new(),
        }
    }
}

/// One project's extra test, build and lint programs.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimeProjectCommands {
    pub test: Vec<String>,
    pub build: Vec<String>,
    pub lint: Vec<String>,
}

/// Case-insensitive globs (`*` only) over a subagent's `agentType`. The reviewer list is tried first.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimeRolesConfig {
    pub reviewer: Vec<String>,
    pub implementer: Vec<String>,
}

impl Default for DevtimeRolesConfig {
    fn default() -> Self {
        Self {
            reviewer: owned(&["*review*"]),
            implementer: owned(&["*executor*", "*implement*", "general-purpose"]),
        }
    }
}

/// The words the parser and the rules match in memory. Only the derived flag or token is ever stored.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimeVocabConfig {
    /// A prompt that opens with one of these counts as a correction of the previous answer.
    pub correction_openers: Vec<String>,
    /// Model families, weakest first.
    pub model_strength: Vec<String>,
    /// Error class to extra substrings that classify a failed tool result into it.
    pub error_signatures: BTreeMap<String, Vec<String>>,
}

impl Default for DevtimeVocabConfig {
    fn default() -> Self {
        let mut error_signatures = BTreeMap::new();
        error_signatures.insert(
            "wrong_shell".to_string(),
            owned(&[
                "is not recognized as the name of a cmdlet",
                "is not a valid statement separator",
                "ParserError",
                "Windows Subsystem for Linux",
                "C:/Program Files/Git/",
            ]),
        );
        error_signatures.insert(
            "hook_block".to_string(),
            owned(&["pre-commit hook", "hook rejected", "hook declined"]),
        );
        error_signatures.insert(
            "edit_not_found".to_string(),
            owned(&[
                "matches of the string to replace",
                "File has not been read yet",
            ]),
        );
        error_signatures.insert("permission_denied".to_string(), Vec::new());
        Self {
            correction_openers: owned(&[
                "não",
                "nao",
                "não era isso",
                "nao era isso",
                "errado",
                "está errado",
                "isso não",
                "that's not",
                "that is not",
                "not what i",
                "wrong",
                "no,",
                "nope",
            ]),
            model_strength: owned(&["haiku", "sonnet", "opus"]),
            error_signatures,
        }
    }
}

/// Every numeric threshold a rule compares against.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimeThresholdsConfig {
    /// A Grep/Glob streak without an edit.
    pub d3_search_burst: u32,
    /// FLAILING: a streak without a Read or an Edit.
    pub d3_flailing_burst: u32,
    pub d5_foreground_agent_seconds: u64,
    pub d6_foreground_command_seconds: u64,
    /// THRASH.
    pub thrash_repeats: u32,
    pub thrash_reset_calls: u32,
    /// LATE SCOPE.
    pub late_scope_fraction: f64,
    pub late_scope_min_files: u32,
    pub d8_poll_repeats: u32,
    pub d9_context_tokens: i64,
    pub f_min_sessions: u32,
    pub f_sequence_len: u32,
    pub f_window_days: u32,
}

impl Default for DevtimeThresholdsConfig {
    fn default() -> Self {
        Self {
            d3_search_burst: 6,
            d3_flailing_burst: 4,
            d5_foreground_agent_seconds: 120,
            d6_foreground_command_seconds: 120,
            thrash_repeats: 3,
            thrash_reset_calls: 40,
            late_scope_fraction: 0.30,
            late_scope_min_files: 3,
            d8_poll_repeats: 3,
            d9_context_tokens: 250_000,
            f_min_sessions: 3,
            f_sequence_len: 3,
            f_window_days: 30,
        }
    }
}

/// What counts as an external path, and which file extensions are code.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimePathsConfig {
    /// Globs, case-insensitive, with `\` read as `/`.
    pub external: Vec<String>,
    pub code_extensions: Vec<String>,
}

impl Default for DevtimePathsConfig {
    fn default() -> Self {
        Self {
            external: owned(&["*/temp/*", "*/tmp/*", "*scratchpad*", "*.log", "*.output"]),
            code_extensions: owned(&[
                "rs", "go", "ts", "tsx", "js", "jsx", "mjs", "py", "java", "kt", "cs", "c", "cc",
                "cpp", "h", "hpp", "swift", "rb", "php", "sql", "sh", "ps1",
            ]),
        }
    }
}

/// How a rule's precision is judged.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimePrecisionConfig {
    /// A rule below this precision is flagged out of phase 2.
    pub floor: f64,
    /// Fewer judged cases than this and the precision is not trusted.
    pub min_cases: u32,
    /// Reported while a rule has fewer than `min_cases` cases.
    pub prior_default: f64,
    /// Rule id to its starting precision, when it is not `prior_default`.
    pub priors: BTreeMap<String, f64>,
}

impl Default for DevtimePrecisionConfig {
    fn default() -> Self {
        let mut priors = BTreeMap::new();
        // C2 "starts with low precision".
        priors.insert("C2".to_string(), 0.2);
        Self {
            floor: 0.8,
            min_cases: 20,
            prior_default: 0.5,
            priors,
        }
    }
}

/// When a slow turn that no rule explains is worth listing.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimeUnexplainedConfig {
    pub median_multiple: f64,
    pub min_turn_seconds: u64,
    pub max_explained_fraction: f64,
    /// Main-lane calls per turn that split turns into classes `c0..cN`.
    pub class_bounds: Vec<u32>,
    /// A class with fewer turns has no median, and nothing in it is listed.
    pub min_class_turns: u32,
    pub window_days: u32,
}

impl Default for DevtimeUnexplainedConfig {
    fn default() -> Self {
        Self {
            median_multiple: 3.0,
            min_turn_seconds: 300,
            max_explained_fraction: 0.2,
            class_bounds: vec![0, 5, 20],
            min_class_turns: 10,
            window_days: 30,
        }
    }
}

/// Where the optional adapter sources live. Empty means absent.
#[derive(Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimeAdaptersConfig {
    pub permission_log: String,
    pub heavy_log: String,
}

/// What the grammar alone cannot say: a signature for a class the parser does not have, a fraction
/// outside [0, 1], or a count that must be at least one. A file that fails this is refused whole.
pub fn validate_devtime(config: &DevtimeConfig) -> Result<(), String> {
    validate_actions(&config.actions)?;
    validate_context_fit(&config.context_fit)?;
    let rules = &config.rules;
    for class in rules.vocab.error_signatures.keys() {
        if !RULES_ERROR_CLASSES.contains(&class.as_str()) {
            return Err(format!(
                "rules.vocab.error_signatures names `{class}`, which is not an error class"
            ));
        }
    }
    let fractions = [
        (
            "rules.thresholds.late_scope_fraction",
            rules.thresholds.late_scope_fraction,
        ),
        ("rules.precision.floor", rules.precision.floor),
        (
            "rules.precision.prior_default",
            rules.precision.prior_default,
        ),
        (
            "rules.unexplained.max_explained_fraction",
            rules.unexplained.max_explained_fraction,
        ),
    ];
    for (name, value) in fractions {
        if !(0.0..=1.0).contains(&value) {
            return Err(format!("{name} must be within [0, 1], got {value}"));
        }
    }
    for (rule, prior) in &rules.precision.priors {
        if !(0.0..=1.0).contains(prior) {
            return Err(format!(
                "rules.precision.priors.{rule} must be within [0, 1], got {prior}"
            ));
        }
    }
    let counts = [
        (
            "rules.thresholds.thrash_repeats",
            rules.thresholds.thrash_repeats,
        ),
        (
            "rules.thresholds.d3_search_burst",
            rules.thresholds.d3_search_burst,
        ),
        (
            "rules.thresholds.d3_flailing_burst",
            rules.thresholds.d3_flailing_burst,
        ),
        (
            "rules.thresholds.f_min_sessions",
            rules.thresholds.f_min_sessions,
        ),
        (
            "rules.thresholds.f_sequence_len",
            rules.thresholds.f_sequence_len,
        ),
        (
            "rules.thresholds.f_window_days",
            rules.thresholds.f_window_days,
        ),
    ];
    for (name, value) in counts {
        if value == 0 {
            return Err(format!("{name} must be at least 1"));
        }
    }
    Ok(())
}

/// `~/.nucleos/devtime.yaml`'s grammar, and the only place that decides what a valid one is.
/// Refuses unknown keys and malformed YAML; [`load_devtime_config`] turns that refusal into defaults.
pub fn parse_devtime_config(contents: &str) -> Result<DevtimeConfig, String> {
    let config =
        serde_yaml::from_str::<DevtimeConfig>(contents).map_err(|error| error.to_string())?;
    validate_devtime(&config)?;
    Ok(config)
}

pub fn load_devtime_config(path: &Path) -> DevtimeConfig {
    if !path.exists() {
        return DevtimeConfig::default();
    }
    match std::fs::read_to_string(path).map(|text| parse_devtime_config(&text)) {
        Ok(Ok(config)) => config,
        Ok(Err(error)) => {
            tracing::warn!(%error, path = %path.display(), "devtime config: could not be parsed; defaults apply");
            DevtimeConfig::default()
        }
        Err(error) => {
            tracing::warn!(%error, path = %path.display(), "devtime config: could not be read; defaults apply");
            DevtimeConfig::default()
        }
    }
}

/// Where the thresholds a findings request ran under came from. Reported to the page, which shows no
/// note for `File` and one line for either of the others, so the default precision thresholds are
/// never shown as if they were the stored ones.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThresholdsSource {
    /// The stored `devtime` document applies. Named after the file that document replaced, because
    /// `file` is the value the shell reads.
    #[default]
    File,
    /// A file that turned invalid, its last version that parsed applying. Only the test-only file
    /// cache below answers this now: the daemon reads the document, and a write that does not
    /// validate is refused rather than stored. The shell still has a line for it.
    LastGood,
    /// No document is stored, or the stored one cannot be read: the defaults apply.
    Default,
}

/// One file's cache slot: the (length, mtime) of the last stat that was read, the last config that
/// parsed, and whether that read was a refusal (so an unchanged bad file is not re-read, or
/// re-logged, on every request).
#[cfg(test)]
pub(super) struct DevtimeCacheEntry {
    len: u64,
    modified: Option<std::time::SystemTime>,
    last_good: Option<DevtimeConfig>,
    invalid: bool,
}

#[cfg(test)]
pub(super) type DevtimeCache =
    std::sync::Mutex<std::collections::HashMap<std::path::PathBuf, DevtimeCacheEntry>>;

/// A config and where it came from.
#[cfg(test)]
pub(super) type ResolvedDevtime = (DevtimeConfig, ThresholdsSource);

/// The devtime config at `path`, re-read only when the file's length or modification time moved.
///
/// Test-only: the daemon reads the `devtime` document (`http/analytics.rs`), and keeping this out of
/// production means code still reaching for the file does not compile.
///
/// An invalid edit keeps the last version that parsed (defaults only if none ever did) and is
/// logged once per file change, not once per request. A vanished file is the defaults.
#[cfg(test)]
pub(super) fn cached_devtime_config(path: &Path, cache: &DevtimeCache) -> ResolvedDevtime {
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    let Ok(meta) = std::fs::metadata(path) else {
        cache.remove(path);
        return (DevtimeConfig::default(), ThresholdsSource::Default);
    };
    let (len, modified) = (meta.len(), meta.modified().ok());
    // An unreadable mtime never hits: with only the length to go on, a same-length edit would be
    // served stale.
    let hit = cache
        .get(path)
        .filter(|hit| modified.is_some() && hit.len == len && hit.modified == modified)
        .and_then(devtime_answer);
    if let Some(answer) = hit {
        return answer;
    }
    let loaded = std::fs::read_to_string(path)
        .map_err(|error| error.to_string())
        .and_then(|text| parse_devtime_config(&text));
    let last_good = cache.get(path).and_then(|hit| hit.last_good.clone());
    match loaded {
        Ok(config) => {
            cache.insert(
                path.to_path_buf(),
                DevtimeCacheEntry {
                    len,
                    modified,
                    last_good: Some(config.clone()),
                    invalid: false,
                },
            );
            (config, ThresholdsSource::File)
        }
        Err(error) => {
            tracing::error!(
                %error,
                path = %path.display(),
                "devtime config: could not be loaded; keeping the last good thresholds"
            );
            let entry = DevtimeCacheEntry {
                len,
                modified,
                last_good,
                invalid: true,
            };
            let answer = devtime_answer(&entry);
            cache.insert(path.to_path_buf(), entry);
            answer.unwrap_or((DevtimeConfig::default(), ThresholdsSource::Default))
        }
    }
}

/// What a cache slot answers while its file is unchanged. `None` only for a slot that has nothing
/// to answer with, which cannot be a hit.
#[cfg(test)]
fn devtime_answer(entry: &DevtimeCacheEntry) -> Option<ResolvedDevtime> {
    match (&entry.last_good, entry.invalid) {
        (Some(config), false) => Some((config.clone(), ThresholdsSource::File)),
        (Some(config), true) => Some((config.clone(), ThresholdsSource::LastGood)),
        (None, true) => Some((DevtimeConfig::default(), ThresholdsSource::Default)),
        (None, false) => None,
    }
}

/// The per-action floor on the shadow hit rate.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimeHitRateMin {
    pub inject: f64,
    pub propose: f64,
}

impl Default for DevtimeHitRateMin {
    fn default() -> Self {
        Self {
            inject: 0.6,
            propose: 0.5,
        }
    }
}

/// The automatic actions' thresholds. A partial or absent
/// block is valid: every field has the spec default.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimeActionsConfig {
    /// Global switch: false puts every pair in `off`.
    pub enabled: bool,
    pub precision_wilson_lower: f64,
    pub effect_min_resolved: u32,
    pub effect_min_sessions: u32,
    pub effect_min_days: u32,
    pub shadow_hit_rate_min: DevtimeHitRateMin,
    pub min_mean_hit_cost_ms: u64,
    pub inject_window_days: u32,
    pub inject_min_count: u32,
    pub inject_min_cost_ms: u64,
    pub inject_max_per_session: u32,
    pub inject_cooldown_days: u32,
    pub propose_min_sessions: u32,
    pub propose_min_cost_ms: u64,
    pub propose_window_days: u32,
    pub propose_max_open: u32,
    pub human_min_marks: u32,
    pub holdout_fraction: f64,
    pub rollback_window: u32,
    pub reentry_days: u32,
    /// Action to the rule ids that start in shadow.
    pub pairs: BTreeMap<String, Vec<String>>,
}

impl Default for DevtimeActionsConfig {
    fn default() -> Self {
        let mut pairs = BTreeMap::new();
        pairs.insert(
            "inject".to_string(),
            owned(&["D3", "D6", "D4", "D5", "CTX"]),
        );
        pairs.insert(
            "propose".to_string(),
            owned(&["F1", "F2", "E2", "B6", "B2", "B3"]),
        );
        Self {
            enabled: true,
            precision_wilson_lower: 0.6,
            effect_min_resolved: 30,
            effect_min_sessions: 10,
            effect_min_days: 14,
            shadow_hit_rate_min: DevtimeHitRateMin::default(),
            min_mean_hit_cost_ms: 30_000,
            inject_window_days: 14,
            inject_min_count: 3,
            inject_min_cost_ms: 120_000,
            inject_max_per_session: 3,
            inject_cooldown_days: 3,
            propose_min_sessions: 3,
            propose_min_cost_ms: 600_000,
            propose_window_days: 14,
            propose_max_open: 5,
            human_min_marks: 5,
            holdout_fraction: 0.10,
            rollback_window: 30,
            reentry_days: 14,
            pairs,
        }
    }
}

/// Refuses a fraction outside [0, 1] and an injection cap of zero.
fn validate_actions(actions: &DevtimeActionsConfig) -> Result<(), String> {
    let fractions = [
        ("actions.holdout_fraction", actions.holdout_fraction),
        (
            "actions.precision_wilson_lower",
            actions.precision_wilson_lower,
        ),
        (
            "actions.shadow_hit_rate_min.inject",
            actions.shadow_hit_rate_min.inject,
        ),
        (
            "actions.shadow_hit_rate_min.propose",
            actions.shadow_hit_rate_min.propose,
        ),
    ];
    for (name, value) in fractions {
        if !(0.0..=1.0).contains(&value) {
            return Err(format!("{name} must be within [0, 1], got {value}"));
        }
    }
    if actions.inject_max_per_session == 0 {
        return Err("actions.inject_max_per_session must be at least 1".to_string());
    }
    Ok(())
}

/// The context-fit card's thresholds. A partial or absent block is valid: every field has the spec default.
#[derive(Debug, Clone, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq)]
#[serde(default, deny_unknown_fields)]
pub struct DevtimeContextFitConfig {
    // under (u1): reads outside the owned paths and pointers before the first edit.
    pub u1_reads: u32,
    // over (o1): the share of pointers never read.
    pub o1_unread_share: f64,
    // over (o2): the initial context as a share of the node's ceiling.
    pub o2_initial_share: f64,
    // over (o3): the percentile of tokens per changed line among the same layer's nodes, the
    // window of days it is taken over and the fewest nodes it needs before it speaks.
    pub o3_pct: u32,
    pub o3_window_days: u32,
    pub o3_min_nodes: u32,
    // split (s2): handoffs from one node.
    pub s2_handoffs: u32,
    // split (s5): the context peak as a share of the ceiling, without closing done.
    pub s5_peak_share: f64,
    // learning (`context_fit/learn.rs`): nodes that must agree before a pointer is suggested or
    // retired, cards a layer needs before its budget is judged, the share of `split` cards that
    // proposes a smaller budget, the share of small fits that proposes a larger one, the peak
    // percent of the ceiling under which a fit counts as small, the proposed budget as a percent
    // of the current one (down, up), the days of cards looked at, the most cards read per layer
    // and the most learned pointers appended to one node.
    pub learn_min_nodes: u32,
    pub learn_budget_min_nodes: u32,
    pub learn_split_share: f64,
    pub learn_small_fit_share: f64,
    pub learn_small_peak_percent: u32,
    pub learn_step_down_percent: u32,
    pub learn_step_up_percent: u32,
    pub learn_window_days: u32,
    pub learn_sample_limit: u32,
    pub learn_max_pointers: u32,
    // the most closed nodes whose card is missing or of an older `rules_version` that one close
    // recomputes (`context_fit::store::record_close`); 0 turns the recompute off.
    pub recompute_batch: u32,
}

impl Default for DevtimeContextFitConfig {
    fn default() -> Self {
        Self {
            u1_reads: 8,
            o1_unread_share: 0.5,
            o2_initial_share: 0.4,
            o3_pct: 90,
            o3_window_days: 30,
            o3_min_nodes: 20,
            s2_handoffs: 2,
            s5_peak_share: 0.8,
            learn_min_nodes: 3,
            learn_budget_min_nodes: 10,
            learn_split_share: 0.3,
            learn_small_fit_share: 0.5,
            learn_small_peak_percent: 30,
            learn_step_down_percent: 75,
            learn_step_up_percent: 125,
            learn_window_days: 30,
            learn_sample_limit: 300,
            learn_max_pointers: 5,
            recompute_batch: 20,
        }
    }
}

/// Refuses a share outside [0, 1] and a percentile outside 1..=99.
fn validate_context_fit(fit: &DevtimeContextFitConfig) -> Result<(), String> {
    for (name, value) in [
        ("context_fit.o1_unread_share", fit.o1_unread_share),
        ("context_fit.o2_initial_share", fit.o2_initial_share),
        ("context_fit.s5_peak_share", fit.s5_peak_share),
        ("context_fit.learn_split_share", fit.learn_split_share),
        (
            "context_fit.learn_small_fit_share",
            fit.learn_small_fit_share,
        ),
    ] {
        if !(0.0..=1.0).contains(&value) {
            return Err(format!("{name} must be within [0, 1], got {value}"));
        }
    }
    if !(1..=99).contains(&fit.o3_pct) {
        return Err(format!(
            "context_fit.o3_pct must be within 1..=99, got {}",
            fit.o3_pct
        ));
    }
    for (name, value) in [
        ("learn_min_nodes", fit.learn_min_nodes),
        ("learn_budget_min_nodes", fit.learn_budget_min_nodes),
        ("learn_small_peak_percent", fit.learn_small_peak_percent),
        ("learn_step_down_percent", fit.learn_step_down_percent),
        ("learn_step_up_percent", fit.learn_step_up_percent),
        ("learn_window_days", fit.learn_window_days),
        ("learn_sample_limit", fit.learn_sample_limit),
        ("o3_window_days", fit.o3_window_days),
    ] {
        if value == 0 {
            return Err(format!("context_fit.{name} must be at least 1"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod context_fit_tests {
    use super::*;

    #[test]
    fn the_learn_defaults_and_the_recompute_batch_live_in_the_default_struct() {
        let fit = parse_devtime_config("enabled: true\n")
            .expect("parses")
            .context_fit;
        assert_eq!(fit.learn_min_nodes, 3);
        assert_eq!(fit.learn_budget_min_nodes, 10);
        assert_eq!(fit.learn_split_share, 0.3);
        assert_eq!(fit.learn_small_fit_share, 0.5);
        assert_eq!(fit.learn_step_down_percent, 75);
        assert_eq!(fit.learn_step_up_percent, 125);
        assert_eq!(fit.recompute_batch, 20);
    }

    /// Every field of the section, set to a value that is not its default, reaches `Thresholds`.
    #[test]
    fn a_non_default_yaml_value_reaches_every_threshold_field() {
        let yaml = "context_fit:\n  u1_reads: 11\n  o1_unread_share: 0.61\n  o2_initial_share: 0.52\n  \
            o3_pct: 77\n  o3_window_days: 13\n  o3_min_nodes: 9\n  s2_handoffs: 4\n  s5_peak_share: 0.71\n  \
            learn_min_nodes: 6\n  learn_budget_min_nodes: 17\n  learn_split_share: 0.41\n  \
            learn_small_fit_share: 0.62\n  learn_small_peak_percent: 22\n  learn_step_down_percent: 66\n  \
            learn_step_up_percent: 140\n  learn_window_days: 45\n  learn_sample_limit: 123\n  \
            learn_max_pointers: 8\n  recompute_batch: 7\n";
        let got = parse_devtime_config(yaml).expect("parses").context_fit;
        let want = DevtimeContextFitConfig {
            u1_reads: 11,
            o1_unread_share: 0.61,
            o2_initial_share: 0.52,
            o3_pct: 77,
            o3_window_days: 13,
            o3_min_nodes: 9,
            s2_handoffs: 4,
            s5_peak_share: 0.71,
            learn_min_nodes: 6,
            learn_budget_min_nodes: 17,
            learn_split_share: 0.41,
            learn_small_fit_share: 0.62,
            learn_small_peak_percent: 22,
            learn_step_down_percent: 66,
            learn_step_up_percent: 140,
            learn_window_days: 45,
            learn_sample_limit: 123,
            learn_max_pointers: 8,
            recompute_batch: 7,
        };
        assert_eq!(got, want);
        let default = DevtimeContextFitConfig::default();
        // Guard: the test really changes every field (a new field must be added here).
        let (a, b) = (
            serde_json::to_value(&got).unwrap(),
            serde_json::to_value(&default).unwrap(),
        );
        for (key, value) in a.as_object().unwrap() {
            assert_ne!(value, &b[key], "{key} is left at its default in this test");
        }
    }

    #[test]
    fn a_learn_threshold_of_zero_is_refused() {
        let error = parse_devtime_config("context_fit:\n  learn_min_nodes: 0\n")
            .expect_err("zero is refused");
        assert!(error.contains("learn_min_nodes"), "{error}");
    }

    #[test]
    fn a_learn_share_outside_zero_to_one_is_refused() {
        let error =
            parse_devtime_config("context_fit:\n  learn_split_share: 1.5\n").expect_err("refused");
        assert!(error.contains("learn_split_share"), "{error}");
    }

    #[test]
    fn a_zero_recompute_batch_is_accepted_and_turns_the_recompute_off() {
        let fit = parse_devtime_config("context_fit:\n  recompute_batch: 0\n")
            .expect("parses")
            .context_fit;
        assert_eq!(fit.recompute_batch, 0);
    }
}

#[cfg(test)]
mod actions_tests {
    use super::*;

    #[test]
    fn missing_actions_block_gives_the_spec_defaults() {
        let config = parse_devtime_config("enabled: true\n").expect("parses");
        let a = config.actions;
        assert!(a.enabled);
        assert_eq!(a.precision_wilson_lower, 0.6);
        assert_eq!(a.effect_min_resolved, 30);
        assert_eq!(a.effect_min_sessions, 10);
        assert_eq!(a.effect_min_days, 14);
        assert_eq!(a.shadow_hit_rate_min.inject, 0.6);
        assert_eq!(a.shadow_hit_rate_min.propose, 0.5);
        assert_eq!(a.min_mean_hit_cost_ms, 30_000);
        assert_eq!(a.inject_window_days, 14);
        assert_eq!(a.inject_min_count, 3);
        assert_eq!(a.inject_min_cost_ms, 120_000);
        assert_eq!(a.inject_max_per_session, 3);
        assert_eq!(a.inject_cooldown_days, 3);
        assert_eq!(a.propose_min_sessions, 3);
        assert_eq!(a.propose_min_cost_ms, 600_000);
        assert_eq!(a.propose_window_days, 14);
        assert_eq!(a.propose_max_open, 5);
        assert_eq!(a.human_min_marks, 5);
        assert_eq!(a.holdout_fraction, 0.10);
        assert_eq!(a.rollback_window, 30);
        assert_eq!(a.reentry_days, 14);
        assert_eq!(a.pairs["inject"], vec!["D3", "D6", "D4", "D5", "CTX"]);
        assert_eq!(a.pairs["propose"], vec!["F1", "F2", "E2", "B6", "B2", "B3"]);
    }

    #[test]
    fn retention_days_defaults_to_180_and_accepts_zero() {
        assert_eq!(DevtimeConfig::default().retention_days, 180);
        let config = parse_devtime_config(
            "retention_days: 0
",
        )
        .expect("parses");
        assert_eq!(config.retention_days, 0);
    }

    #[test]
    fn partial_actions_block_keeps_the_other_defaults() {
        let config =
            parse_devtime_config("actions:\n  inject_max_per_session: 2\n").expect("parses");
        assert_eq!(config.actions.inject_max_per_session, 2);
        assert_eq!(config.actions.inject_cooldown_days, 3);
    }

    #[test]
    fn unknown_actions_key_is_refused() {
        assert!(parse_devtime_config("actions:\n  bogus_key: 1\n").is_err());
    }

    #[test]
    fn holdout_fraction_outside_unit_interval_is_refused() {
        assert!(parse_devtime_config("actions:\n  holdout_fraction: 1.5\n").is_err());
        assert!(parse_devtime_config("actions:\n  holdout_fraction: -0.1\n").is_err());
        assert!(parse_devtime_config("actions:\n  holdout_fraction: 0.25\n").is_ok());
    }

    #[test]
    fn zero_inject_max_per_session_is_refused() {
        assert!(parse_devtime_config("actions:\n  inject_max_per_session: 0\n").is_err());
    }
}
