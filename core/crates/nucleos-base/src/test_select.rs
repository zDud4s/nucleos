//! Which groups of a project's test map a set of changed paths activates.
//!
//! [`select`] is pure: the map and the paths in, the units out. The one question that needs the
//! filesystem — which paths are safe to hand a test runner as arguments — is [`vet`], which the
//! caller asks first and passes in.

use std::collections::BTreeSet;
use std::path::Path;

use serde::Serialize;

use crate::tests_map::{DIRS, FILES, FILTER, Group, TestsMap, matches};

/// One command to run, and why it was chosen.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Unit {
    pub group: String,
    pub argv: Vec<String>,
    pub reason: Reason,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Reason {
    /// A path in `full_sweep` (or the map itself) was touched: every group runs.
    FullSweep { path: String },
    /// A path no group claims and `no_test` does not excuse was touched: every group runs.
    Unclaimed,
    /// These paths, all claimed by the group.
    Paths { paths: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Selection {
    pub units: Vec<Unit>,
    /// Paths nothing in the map accounts for. Not an error — the map is a conservative superset
    /// — but a sign it is incomplete, which the caller reports.
    pub unclaimed: Vec<String>,
    pub full: bool,
}

/// The module map and the tests that read it (`core/tests/module_map.rs`, compiled into the
/// daemon's unit tests by `core/src/test_wiring.rs`). Built in, see [`filtered`].
const MODULE_MAP: &str = "core/MODULE_MAP.md";
const MODULE_MAP_EXPR: &str = "test(/^test_wiring::module_map::/)";

/// The units `changed` needs, in this order:
/// 1. a path in `full_sweep` runs every group's `command`;
/// 2. a path a group claims activates that group — before `no_test` is consulted;
/// 3. a path in `no_test` is ignored;
/// 4. any other path is unclaimed and runs every group's `command`.
///
/// A group with `sweep: false` sits out 1 and 4: only the paths it claims activate it.
///
/// An active group with a `select` template runs it filled with its paths that are in
/// `fillable` (see [`vet`]); with none of them fillable — every one deleted, say — it runs
/// `command`, which tests at least as much.
///
/// With `filters` on, an active group that declares `filters` whose claimed paths ALL match some
/// filter runs its `select` with `{filter}` set to the union of the matched `expr`s; one path
/// outside every filter runs `command`. Iteration runs and a tree branch's own gate
/// (`submit_narrowed`) turn it on. The postgate, probe, flake-check, integration and any run that
/// leaves land evidence pass `false`: they measure the whole group. A group whose `select` is the
/// gate script (`gates.sh core --filter {filter}`) keeps fmt, clippy and the invariants in a
/// filtered run; only its test step is narrowed, and a filter that matches no test stays red.
/// Such a group also has one built-in filter: `core/MODULE_MAP.md` runs the tests that read it.
///
/// A group that runs the gate script also derives filters nobody declared: a `.rs` path under
/// `core/src/<module>` hits `test(/^<module>::/)` plus the modules whose tests use it, and every
/// union but a module-map-only one carries the wiring and source-reading guards. `UNMAPPABLE`
/// paths still run `command`.
pub fn select(
    map: &TestsMap,
    changed: &[String],
    fillable: &BTreeSet<String>,
    filters: bool,
) -> Selection {
    let changed: BTreeSet<String> = changed.iter().map(|path| normalize(path)).collect();
    let sweep = changed.iter().find(|path| map.sweeps(path)).cloned();
    let unclaimed: Vec<String> = changed
        .iter()
        .filter(|path| {
            !map.sweeps(path)
                && !map.tests.groups.values().any(|group| group.claims(path))
                && !map.untested(path)
        })
        .cloned()
        .collect();
    let full = sweep.is_some() || !unclaimed.is_empty();

    let mut units = Vec::new();
    for (name, group) in &map.tests.groups {
        let command = || crate::gate::split_command(&group.command).unwrap_or_default();
        if full && group.sweep {
            let reason = match &sweep {
                Some(path) => Reason::FullSweep { path: path.clone() },
                None => Reason::Unclaimed,
            };
            units.push(Unit {
                group: name.clone(),
                argv: command(),
                reason,
            });
            continue;
        }
        let claimed: Vec<String> = changed
            .iter()
            .filter(|path| group.claims(path))
            .cloned()
            .collect();
        if claimed.is_empty() {
            continue;
        }
        if filters && let Some(argv) = filtered(group, &claimed) {
            units.push(Unit {
                group: name.clone(),
                argv,
                reason: Reason::Paths { paths: claimed },
            });
            continue;
        }
        let files: Vec<&String> = claimed
            .iter()
            .filter(|path| fillable.contains(*path))
            .collect();
        let argv = match &group.select {
            Some(template) if !files.is_empty() => fill(template, &files).unwrap_or_else(command),
            _ => command(),
        };
        units.push(Unit {
            group: name.clone(),
            argv,
            reason: Reason::Paths { paths: claimed },
        });
    }
    Selection {
        units,
        unclaimed,
        full,
    }
}

/// The group's `select` filled with the union of the filters its claimed paths hit, or `None`
/// when the group has no filters or some path hits none (the caller then runs `command`). The
/// union is one argv word, each expression parenthesised when there are several.
///
/// [`MODULE_MAP`] hits [`MODULE_MAP_EXPR`] without being declared, but only for a `select` that is
/// `scripts/gates.sh core`: that runs the daemon's tests whatever crates it narrows to, and runs no
/// test step at all for a docs-only diff. Any other command may not build those tests.
///
/// Such a `select` also derives a term for every path [`module_of`] maps, plus the modules whose
/// test code names them ([`dependents`]), and carries [`guard_terms`] — unless [`MODULE_MAP`] is
/// the only claimed path, which keeps its own built-in narrowing.
fn filtered(group: &Group, claimed: &[String]) -> Option<Vec<String>> {
    let template = group.select.as_deref()?;
    if group.filters.is_empty() {
        return None;
    }
    let words = crate::gate::split_command(template).ok()?;
    let gate_script = words
        .windows(2)
        .any(|pair| pair == ["scripts/gates.sh", "core"]);
    let mut exprs: Vec<&str> = Vec::new();
    let mut modules = std::collections::BTreeSet::new();
    let mut module_map = false;
    // The guards belong to every narrowed run but the module map's own: that path is a document,
    // and the built-in already names the only tests that read it.
    let mut guarded = false;
    for path in claimed {
        let built_in = gate_script && path == MODULE_MAP;
        let mut hit = built_in;
        module_map |= built_in;
        guarded |= !built_in;
        for filter in &group.filters {
            if filter.paths.iter().any(|pattern| matches(pattern, path)) {
                hit = true;
                let expr = filter.expr.trim();
                if !exprs.contains(&expr) {
                    exprs.push(expr);
                }
            }
        }
        if gate_script && let Some(module) = module_of(path) {
            // A declared filter is the narrower statement about its own paths, so it stands in
            // for the derived term; the dependents are added either way.
            if !hit {
                modules.insert(module);
            }
            // One at a time: `extend` would pin the set's element lifetime to the `'static`
            // table's, and `module` above is borrowed from `claimed`.
            for dependent in dependents(module) {
                modules.insert(dependent);
            }
            hit = true;
        }
        if !hit {
            return None;
        }
    }
    // Keep the filters' declaration order whatever order the paths hit them in.
    exprs.sort_by_key(|expr| {
        group
            .filters
            .iter()
            .position(|filter| filter.expr.trim() == *expr)
    });
    if module_map && !exprs.contains(&MODULE_MAP_EXPR) {
        exprs.push(MODULE_MAP_EXPR);
    }
    let mut terms: Vec<String> = exprs.iter().map(|expr| (*expr).to_string()).collect();
    if gate_script {
        for module in modules {
            let term = module_term(module);
            if !exprs
                .iter()
                .any(|expr| expr.split(" | ").any(|part| part == term))
            {
                terms.push(term);
            }
        }
        if guarded {
            terms.extend(guard_terms());
        }
    }
    let union = match terms.as_slice() {
        [one] => one.clone(),
        many => many
            .iter()
            .map(|term| format!("({term})"))
            .collect::<Vec<_>>()
            .join(" | "),
    };
    let mut argv = Vec::new();
    for word in words {
        argv.push(if word == FILTER { union.clone() } else { word });
    }
    Some(argv)
}

/// Files under `core/src` whose test names do not follow their path: crate roots, the wiring
/// guards' mount point, and `#[path]` modules mounted under another module. A change to one runs
/// the whole group. An entry ending in `/` covers everything below it.
const UNMAPPABLE: &[&str] = &[
    "app.rs",
    "engines/adapters/claude/fleet/",
    "engines/adapters/codex/fleet.rs",
    "engines_descriptor.rs",
    "engines_unit_config.rs",
    "http_lib.rs",
    "lib.rs",
    "main.rs",
    "map/states_live.rs",
    "test_wiring.rs",
    "transition/ratchet_tests.rs",
];

/// How the module holding the owner's own notes is spelled in [`TESTS_USE`] and in
/// [`SOURCE_GUARDS`]. A guard of the core crate (`no_core_module_but_eight_mentions_...`) asserts
/// that the lower-case name appears in the production code of no module but the handful the notes
/// spec lets reach the notes, and it scans this crate too. These two tables are test-selection
/// data: they name a module and a few test functions for a test runner's filter, and nothing here
/// can reach the notes at all, since `nucleos-base` is a dependency of the core and cannot call
/// into it. So they carry the name in this shape and [`expanded`] puts it back before anything
/// compares it to a module name or builds a filter term from it.
const NOTES_IN_CAPITALS: &str = "owner_NOTES";

/// `text` with every [`NOTES_IN_CAPITALS`] replaced by the module name it stands for.
fn expanded(text: &str) -> String {
    text.replace(NOTES_IN_CAPITALS, &NOTES_IN_CAPITALS.to_lowercase())
}

/// [`TESTS_USE`] as the module names it means, expanded once per process.
fn tests_use() -> &'static str {
    static TABLE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    TABLE.get_or_init(|| expanded(TESTS_USE)).as_str()
}

/// `module: modules its test code names`, one module per line: a change to any of the latter also
/// runs the tests of the former. Taken from the `crate::` paths (and `include_str!` of sources) in
/// test code; it adds to the derived filter and never replaces it. Read it through [`tests_use`],
/// which expands [`NOTES_IN_CAPITALS`].
const TESTS_USE: &str = "
accounts: quota
agent_report: models
agents: channels config engines execution models project workflows
analytics: central chats config devtime governance project
analytics_pipeline: analytics execution governance judge
archive: execution
area: channels distill embed execution governance knowledge project sandbox settings state
assistant: assistants attention auth browser capabilities channels chats config council distill door engines execution files governance hooks integrations judge map mcp_tools models quota relay sandbox sessions state work_nodes
assistant_types: chats
assistants: assistant_types chats config engines execution mcp_tools models
auth: assistant_types assistants browser channels council daemon_client execution governance integrations judge mcp_tools quota remote sandbox state team
automations: config project task_claims
brain_folders: area backfill brief knowledge owner_NOTES source_scan themes
brain_tree: brain_folders brief knowledge
brief: council embed execution knowledge source_scan
browser: assistant_types assistants attention auth chats council daemon_client execution integrations judge proposals quota settings state tree_job
capabilities: config execution governance integrations machine_config models
capture: distill
central: agents auth execution machine_id onboarding remote settings
channels: assistant assistant_types auth capture chats execution files governance health hooks integrations project proposals remote settings sidecar state tree_job
chats: assistant_types engines execution governance sessions
conductor: assistant_types channels chats execution governance sessions state tree_job
config: capabilities engines execution git_bash judge models project settings
consolidate: area knowledge workflow_records
context_fit: config execution tree_job work_nodes
context_refs: mcp_tools team
council: assistants auth browser capabilities channels chats config engines execution governance integrations judge machine_config models quota state workflows
daemon_client: execution
decision_events: area tree_job
devtime: accounts analytics central config settings
distill: area assistants capture channels chats embed execution knowledge map models owner_NOTES source_scan team themes tree_job workflow_records
embed: models
engines: accounts agents config daemon_client execution models settings
execution: accounts agents assistant_types assistants attention auth automations brief browser channels conductor config context_refs council daemon_client distill engines governance integrations judge knowledge loadout machine_id mcp_tools models phase_prompt project proposals quota repo_trigger resources role_policy sandbox seed settings speed state task_claims team tool_loadout transition tree_job verify wip workflows
fleet: channels
governance: assistants auth browser config council data_dir engines execution integrations judge models onboarding project proposals quota settings settings_cli source_scan state tree_job verify wip workflows
health: automations channels config distill governance models settings sidecar state
hooks: assistants auth browser channels chats conductor config council execution governance integrations judge mcp_tools models project proposals quota role_policy sessions state task_claims team telemetry_writer tests_map_merge tree_job
http: accounts area assistant assistant_types assistants auth brain_folders brain_tree brief browser capabilities central channels chats config council daemon_client decision_events devtime distill engines execution files governance hooks integrations judge knowledge machine_config machine_id map models onboarding owner_NOTES presets project proposals quota relay remote role_policy sessions settings shutdown state task_claims tool_loadout tree_job verify workflows
integrations: assistant_types assistants attention auth browser config council door execution governance health judge machine_config models project proposals quota repo_trigger state
judge: governance project
knowledge: brain_folders brief consolidate embed execution owner_NOTES workflow_records
loadout: context_refs knowledge mcp_tools tool_loadout
machine_config: channels config council judge ownership settings
map: execution health models project sandbox token_efficiency transition tree_job verify
mcp_tools: assistants auth browser channels context_refs council daemon_client door execution integrations judge models quota state
models: capabilities config engines execution quota speed
onboarding: engines governance project settings
ops: hooks transition
owner_NOTES: capture channels db distill embed knowledge source_scan
ownership: config project workflows
plan_guard_tests: tree_cost
price_refresh: config project settings
project: auth automations chats config execution role_policy settings workflows
proposals: assistants auth browser council execution integrations judge quota state transition
quota: assistants auth browser council execution governance integrations judge sidecar state
relay: assistant_types chats governance
remote: auth sidecar
repo_trigger: assistants attention auth browser council execution integrations judge project quota state
resolver: execution integrations state task_claims
resources: execution tree_job
role_policy: engines execution state
route_index: auth channels execution
sandbox: config execution sessions workflows
seed: workflows
sessions: auth
settings: automations browser channels config engines models project workflows
settings_cli: settings
shutdown: execution proposals
sidecar: config remote
spec_backlog: backoff_store channels execution governance project state transition tree_job verify work_nodes
task_claims: channels execution project transition tree_job verify
team: agents area assistants auth browser capabilities chats config council daemon_client distill embed engines execution files integrations judge mcp_tools models proposals quota sandbox speed state
telemetry_writer: governance
themes: embed execution map models source_scan
token_efficiency: integrations
tool_loadout: mcp_tools
tree_cost: execution governance state
tree_job: accounts backoff_store channels conductor config decision_events engines execution governance integrations mcp_tools models phase_prompt resolver resources spec_backlog state task_claims transition tree_cost tree_journal verify work_nodes
tree_overview: tree_journal
tuner: workflows
unique_keys_bootstrap: unique_keys
unique_keys_recipes: execution tree_job unique_keys
verify: assistants auth backoff_store browser config council execution git_bash governance integrations judge project quota state task_claims transition tree_job
verify_cli: daemon_client
voice_supervisor: execution state
waiting: execution spec_backlog
wip: proposals
work_nodes: node_scope tree_job tree_journal
workflows: agents execution governance project seed settings verify
";

/// Tests that read the source tree (or `.nucleos/`) at run time, so a change to any module can
/// turn them red. Every derived filter includes them, along with every `this_repository*` test.
/// Four of the names carry [`NOTES_IN_CAPITALS`], which [`guard_terms`] expands.
const SOURCE_GUARDS: &[&str] = &[
    "a_state_or_move_a_declared_skeleton_does_not_draw_marks_the_diagram_stale",
    "every_declared_verify_and_spec_status_is_drawn",
    "every_grave_route_is_a_registered_route",
    "every_insert_into_knowledge_or_owner_NOTES_names_a_folder",
    "every_module_that_starts_a_cli_holds_it_in_the_litter",
    "every_non_test_writer_of_knowledge_and_owner_NOTES_names_folder_id",
    "every_route_prefix_is_classified_for_remote_devices",
    "every_status_write_records_its_transition",
    "no_agent_or_gate_spawn_exists_outside_the_sandbox_door",
    "no_context_builds_a_prompt_for_an_agent_without_going_through_the_one_producer",
    "no_core_module_but_eight_mentions_owner_NOTES",
    "no_entity_has_a_state_its_diagram_does_not_draw",
    "no_terminal_write_is_discarded",
    "no_tracing_call_interpolates_mail_content",
    "nothing_launches_an_engine_through_another",
    "nothing_outside_the_sandbox_names_the_switch",
    "only_the_builder_uses_the_headless_preamble",
    "only_the_store_writes_a_tree_job_state_or_manifest",
    "only_themes_its_routes_and_project_exit_name_the_theme_tables",
    "owner_NOTES_submodules_name_no_runner_prompt_or_distill_module",
    "remote_refused_routes_are_registered_and_refused_at_every_level",
    "stepup_routes_are_exactly_the_ticket_and_status_routes",
    "the_owner_never_runs_git_in_a_sandbox_repo",
    "the_tree_branch_skeleton_matches_the_engine",
];

/// The top-level module whose tests carry the name of `path`: `core/src/<module>.rs` or
/// `core/src/<module>/**/*.rs`. `None` for anything else, which leaves the path to the declared
/// filters. A file that is not Rust is a fixture some other module may read, so it is `None` too.
fn module_of(path: &str) -> Option<&str> {
    let below = path.strip_prefix("core/src/")?;
    let listed =
        |entry: &&str| below == *entry || entry.ends_with('/') && below.starts_with(*entry);
    if !below.ends_with(".rs") || UNMAPPABLE.iter().any(listed) {
        return None;
    }
    match below.split_once('/') {
        Some((module, _)) => Some(module),
        None => below.strip_suffix(".rs"),
    }
}

/// The modules whose tests name `module`.
fn dependents(module: &str) -> impl Iterator<Item = &'static str> {
    tests_use()
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(move |(_, uses)| uses.split_whitespace().any(|used| used == module))
        .map(|(user, _)| user)
}

/// The filterset term that selects one module's tests.
fn module_term(module: &str) -> String {
    format!("test(/^{module}::/)")
}

/// The terms every derived filter carries: the wiring guards, which run only inside the step the
/// filter narrows, and the source-reading tests.
fn guard_terms() -> [String; 2] {
    [
        module_term("test_wiring"),
        format!(
            "test(/::(this_repository[a-z0-9_]*|{})$/)",
            expanded(&SOURCE_GUARDS.join("|"))
        ),
    ]
}

/// The most test ids one recheck names; a longer list is not worth a filter expression.
const RECHECK_MAX_IDS: usize = 200;

/// The group's `select` filled to run exactly the tests `ids` name (a fix re-gate re-measures what
/// failed before it measures anything else), or `None` when the group cannot do that: no `select`
/// with a `{filter}` marker, no ids, too many, or an id that is not a plain test path. An id comes
/// out of a runner's output, so it is checked rather than trusted: only `[A-Za-z0-9_:]` passes.
pub fn recheck_argv(group: &Group, ids: &[String]) -> Option<Vec<String>> {
    let template = group.select.as_deref()?;
    if ids.is_empty() || ids.len() > RECHECK_MAX_IDS {
        return None;
    }
    let plain = |id: &String| {
        !id.is_empty()
            && id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == ':')
    };
    if !ids.iter().all(plain) {
        return None;
    }
    let expr = ids
        .iter()
        .map(|id| format!("test(={id})"))
        .collect::<Vec<_>>()
        .join(" | ");
    let words = crate::gate::split_command(template).ok()?;
    if !words.iter().any(|word| word == FILTER) {
        return None;
    }
    Some(
        words
            .into_iter()
            .map(|word| if word == FILTER { expr.clone() } else { word })
            .collect(),
    )
}

/// A template's words with each marker replaced by its paths, every one prefixed `./` so none
/// can begin with `-` (rule 2). `{dirs}` is each path's directory once, `.` for the
/// root.
fn fill(template: &str, files: &[&String]) -> Option<Vec<String>> {
    let dirs: BTreeSet<String> = files
        .iter()
        .map(|path| match path.rsplit_once('/') {
            Some((dir, _)) => format!("./{dir}"),
            None => ".".to_string(),
        })
        .collect();
    let mut argv = Vec::new();
    for word in crate::gate::split_command(template).ok()? {
        match word.as_str() {
            // Only `filtered` fills this one; without a filter hit the group runs whole.
            FILTER => return None,
            FILES => argv.extend(files.iter().map(|path| format!("./{path}"))),
            DIRS => argv.extend(dirs.iter().cloned()),
            _ => argv.push(word),
        }
    }
    Some(argv)
}

fn normalize(path: &str) -> String {
    let path = path.replace('\\', "/");
    path.strip_prefix("./").unwrap_or(&path).to_string()
}

/// The paths among `paths` that may be handed to a test runner as arguments: relative, without
/// `..`, existing in `worktree`, and still inside it once symlinks are resolved (rule 1).
/// They come from agents, so anything else is refused here rather than trusted. A deleted
/// path is not refused as an error — it still activates its group in [`select`] — it just cannot
/// be an argument.
pub fn vet(worktree: &Path, paths: &[String]) -> BTreeSet<String> {
    let Ok(root) = worktree.canonicalize() else {
        return BTreeSet::new();
    };
    paths
        .iter()
        .map(|path| normalize(path))
        .filter(|path| {
            !path.is_empty()
                && !path.starts_with('/')
                && !path.contains(':')
                && path
                    .split('/')
                    .all(|segment| segment != ".." && !segment.is_empty())
        })
        .filter(|path| {
            worktree
                .join(path)
                .canonicalize()
                .is_ok_and(|resolved| resolved.starts_with(&root))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests_map::parse;

    const MAP: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/]
      command: cargo test -p nucleos-core
    py:
      paths: ['**/*.py']
      command: pytest
      select: pytest -q -- {files}
    go:
      paths: [sidecars/]
      command: go test ./...
      select: go test {dirs}
  full_sweep: [scripts/gates.sh]
  no_test: [docs/, core/README.md]
";

    fn map() -> TestsMap {
        parse(MAP).unwrap()
    }

    fn paths(list: &[&str]) -> Vec<String> {
        list.iter().map(|p| p.to_string()).collect()
    }

    fn all_fillable(list: &[&str]) -> BTreeSet<String> {
        list.iter().map(|p| p.to_string()).collect()
    }

    #[test]
    fn a_path_in_one_group_runs_only_that_group() {
        let changed = paths(&["core/src/main.rs"]);
        let selection = select(
            &map(),
            &changed,
            &all_fillable(&["core/src/main.rs"]),
            false,
        );
        assert!(!selection.full);
        assert_eq!(selection.units.len(), 1);
        assert_eq!(selection.units[0].group, "core");
        assert_eq!(
            selection.units[0].argv,
            ["cargo", "test", "-p", "nucleos-core"]
        );
    }

    #[test]
    fn a_select_template_gets_its_files_prefixed_so_none_reads_as_a_flag() {
        let changed = paths(&["tools/-rf.py", "a.py"]);
        let selection = select(
            &map(),
            &changed,
            &all_fillable(&["tools/-rf.py", "a.py"]),
            false,
        );
        assert_eq!(
            selection.units[0].argv,
            ["pytest", "-q", "--", "./a.py", "./tools/-rf.py"]
        );
    }

    #[test]
    fn dirs_are_listed_once_each() {
        let changed = paths(&[
            "sidecars/echo/a.go",
            "sidecars/echo/b.go",
            "sidecars/web/c.go",
        ]);
        let selection = select(
            &map(),
            &changed,
            &all_fillable(&[
                "sidecars/echo/a.go",
                "sidecars/echo/b.go",
                "sidecars/web/c.go",
            ]),
            false,
        );
        assert_eq!(
            selection.units[0].argv,
            ["go", "test", "./sidecars/echo", "./sidecars/web"]
        );
    }

    #[test]
    fn a_deleted_path_still_activates_its_group_and_falls_back_to_the_whole_command() {
        let changed = paths(&["sidecars/echo/gone.go"]);
        let selection = select(&map(), &changed, &BTreeSet::new(), false);
        assert_eq!(selection.units[0].argv, ["go", "test", "./..."]);
    }

    #[test]
    fn a_group_claims_a_path_before_no_test_can_excuse_it() {
        let selection = select(&map(), &paths(&["core/README.md"]), &BTreeSet::new(), false);
        assert_eq!(selection.units.len(), 1);
        assert_eq!(selection.units[0].group, "core");
    }

    #[test]
    fn a_path_in_no_test_runs_nothing() {
        let selection = select(&map(), &paths(&["docs/x.md"]), &BTreeSet::new(), false);
        assert!(selection.units.is_empty() && !selection.full);
    }

    #[test]
    fn an_unclaimed_path_runs_every_group_whole_and_is_reported() {
        let selection = select(&map(), &paths(&["README.md"]), &BTreeSet::new(), false);
        assert!(selection.full);
        assert_eq!(selection.unclaimed, ["README.md"]);
        assert_eq!(selection.units.len(), 3);
        assert!(
            selection
                .units
                .iter()
                .all(|unit| unit.reason == Reason::Unclaimed)
        );
        assert!(selection.units.iter().all(|unit| {
            !unit
                .argv
                .iter()
                .any(|w| w.starts_with("./") && w != "./...")
        }));
    }

    #[test]
    fn touching_the_map_or_a_full_sweep_path_runs_every_group() {
        for path in [crate::tests_map::MAP_FILE, "scripts/gates.sh"] {
            let selection = select(&map(), &paths(&[path]), &BTreeSet::new(), false);
            assert!(selection.full, "{path}");
            assert_eq!(selection.units.len(), 3);
        }
    }

    const NO_SWEEP: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/]
      command: cargo test
    broker:
      paths: [scripts/heavy.py, scripts/gates.sh, scripts/heavy_tests/]
      command: bash scripts/gates.sh broker
      sweep: false
  full_sweep: [scripts/gates.sh, .github/workflows/]
";

    fn groups_for(changed: &[&str]) -> Vec<String> {
        let map = parse(NO_SWEEP).unwrap();
        select(&map, &paths(changed), &BTreeSet::new(), false)
            .units
            .into_iter()
            .map(|unit| unit.group)
            .collect()
    }

    #[test]
    fn a_no_sweep_group_sits_out_unrelated_and_swept_branches() {
        assert_eq!(groups_for(&["core/src/a.rs"]), ["core"]);
        assert_eq!(groups_for(&["README.md"]), ["core"]);
        assert_eq!(groups_for(&[".github/workflows/ci.yml"]), ["core"]);
    }

    #[test]
    fn a_no_sweep_group_still_runs_on_its_own_paths() {
        for path in ["scripts/heavy.py", "scripts/heavy_tests/x.py"] {
            assert_eq!(groups_for(&[path]), ["broker"], "{path}");
        }
        // gates.sh is a full-sweep path too, so core runs with it.
        assert_eq!(groups_for(&["scripts/gates.sh"]), ["broker", "core"]);
    }

    #[test]
    fn vet_keeps_only_existing_paths_inside_the_worktree() {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("core")).unwrap();
        std::fs::write(temp.path().join("core/a.rs"), "").unwrap();
        let vetted = vet(
            temp.path(),
            &paths(&[
                "core/a.rs",
                "core/gone.rs",
                "../x",
                "/etc/passwd",
                "core//a.rs",
            ]),
        );
        assert_eq!(vetted.into_iter().collect::<Vec<_>>(), ["core/a.rs"]);
    }

    const FILTERED: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/]
      command: cargo nextest run -p nucleos-core
      select: cargo nextest run -p nucleos-core -E {filter}
      filters:
        - paths: [core/src/channels/**]
          expr: 'test(/^channels::/)'
        - paths: [core/src/verify/**, core/src/verify.rs]
          expr: 'test(/^verify::/)'
        - paths: [core/src/hooks/**]
          expr: 'test(/^channels::/)'
    go:
      paths: [sidecars/]
      command: go test ./...
";

    fn filtered_map() -> TestsMap {
        parse(FILTERED).unwrap()
    }

    fn run(map: &TestsMap, list: &[&str], filters: bool) -> Vec<String> {
        select(map, &paths(list), &all_fillable(list), filters).units[0]
            .argv
            .clone()
    }

    #[test]
    fn a_recheck_runs_the_select_with_exactly_the_failed_tests() {
        let map = filtered_map();
        let group = &map.tests.groups["core"];
        let ids = vec!["verify::tests::a".to_owned(), "verify::tests::b".to_owned()];
        let argv = recheck_argv(group, &ids).expect("core has a select");
        assert_eq!(
            argv.last().map(String::as_str),
            Some("test(=verify::tests::a) | test(=verify::tests::b)")
        );
        assert_eq!(argv[0], "cargo");
    }

    #[test]
    fn a_recheck_is_refused_without_a_select_or_with_an_unsafe_id() {
        let map = filtered_map();
        let ok = vec!["a::b".to_owned()];
        assert_eq!(recheck_argv(&map.tests.groups["go"], &ok), None);
        let core = &map.tests.groups["core"];
        assert_eq!(recheck_argv(core, &[]), None);
        for bad in ["a b", "a::b) | test(c", "x\"y", ""] {
            assert_eq!(recheck_argv(core, &[bad.to_owned()]), None, "{bad:?}");
        }
        let many: Vec<String> = (0..201).map(|n| format!("t::n{n}")).collect();
        assert_eq!(recheck_argv(core, &many), None);
    }

    #[test]
    fn every_path_matching_a_filter_runs_the_select_with_the_expression() {
        let argv = run(&filtered_map(), &["core/src/channels/mod.rs"], true);
        assert_eq!(
            argv,
            [
                "cargo",
                "nextest",
                "run",
                "-p",
                "nucleos-core",
                "-E",
                "test(/^channels::/)"
            ]
        );
    }

    #[test]
    fn several_filters_become_one_parenthesised_union_word_without_duplicates() {
        let argv = run(
            &filtered_map(),
            &[
                "core/src/channels/a.rs",
                "core/src/verify.rs",
                "core/src/hooks/x.rs",
            ],
            true,
        );
        assert_eq!(argv.len(), 7);
        assert_eq!(argv[6], "(test(/^channels::/)) | (test(/^verify::/))");
    }

    #[test]
    fn one_path_outside_every_filter_runs_the_whole_command() {
        let argv = run(
            &filtered_map(),
            &["core/src/channels/mod.rs", "core/src/other.rs"],
            true,
        );
        assert_eq!(argv, ["cargo", "nextest", "run", "-p", "nucleos-core"]);
    }

    #[test]
    fn the_land_path_never_applies_filters() {
        let argv = run(&filtered_map(), &["core/src/channels/mod.rs"], false);
        assert_eq!(argv, ["cargo", "nextest", "run", "-p", "nucleos-core"]);
    }

    #[test]
    fn a_group_without_filters_is_unchanged_whatever_the_flag() {
        let changed = paths(&["sidecars/echo/a.go"]);
        let fillable = all_fillable(&["sidecars/echo/a.go"]);
        let on = select(&filtered_map(), &changed, &fillable, true);
        let off = select(&filtered_map(), &changed, &fillable, false);
        assert_eq!(on, off);
        assert_eq!(on.units[0].argv, ["go", "test", "./..."]);
    }

    const GATED: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/, Cargo.toml, Cargo.lock]
      command: bash scripts/gates.sh core
      select: bash scripts/gates.sh core --filter {filter}
      filters:
        - paths: [core/src/channels/**]
          expr: 'test(/^channels::/)'
";

    fn gated_map() -> TestsMap {
        parse(GATED).unwrap()
    }

    /// Beside the module map's own built-in the union carries the declared `channels` filter, the
    /// modules whose test code names `channels`, and the guards every derived union carries.
    #[test]
    fn the_module_map_joins_the_union_with_the_tests_that_read_it() {
        let argv = run(
            &gated_map(),
            &["core/MODULE_MAP.md", "core/src/channels/mod.rs"],
            true,
        );
        let mut terms = vec![
            "test(/^channels::/)".to_string(),
            MODULE_MAP_EXPR.to_string(),
        ];
        terms.extend(dependents("channels").map(module_term));
        terms.extend(guard_terms());
        let expected: Vec<String> = terms.iter().map(|term| format!("({term})")).collect();
        let head: Vec<&str> = argv.iter().take(4).map(String::as_str).collect();
        assert_eq!(head, ["bash", "scripts/gates.sh", "core", "--filter"]);
        assert_eq!(argv.len(), 5, "{argv:?}");
        assert_eq!(argv.last(), Some(&expected.join(" | ")), "{argv:?}");
    }

    #[test]
    fn the_module_map_alone_runs_only_the_tests_that_read_it() {
        let argv = run(&gated_map(), &["core/MODULE_MAP.md"], true);
        assert_eq!(
            argv.last().map(String::as_str),
            Some("test(/^test_wiring::module_map::/)")
        );
    }

    #[test]
    fn the_module_map_does_not_narrow_past_a_path_outside_every_filter() {
        for other in [
            "core/src/lib.rs",
            "core/Cargo.toml",
            "Cargo.lock",
            "core/migrations/0001_a.sql",
        ] {
            let argv = run(&gated_map(), &["core/MODULE_MAP.md", other], true);
            assert_eq!(argv, ["bash", "scripts/gates.sh", "core"], "{other}");
        }
    }

    #[test]
    fn the_land_path_runs_the_whole_command_for_the_module_map() {
        let argv = run(
            &gated_map(),
            &["core/MODULE_MAP.md", "core/src/channels/mod.rs"],
            false,
        );
        assert_eq!(argv, ["bash", "scripts/gates.sh", "core"]);
    }

    #[test]
    fn a_select_that_is_not_the_gate_script_has_no_built_in_filter() {
        let argv = run(
            &filtered_map(),
            &["core/MODULE_MAP.md", "core/src/channels/mod.rs"],
            true,
        );
        assert_eq!(argv, ["cargo", "nextest", "run", "-p", "nucleos-core"]);
    }

    /// The nextest test-groups a filter's `serial` may name, from the repository's own config.
    fn nextest_groups(text: &str) -> Vec<String> {
        text.lines()
            .filter_map(|line| line.trim().strip_prefix("[test-groups.")?.strip_suffix(']'))
            .map(|name| name.trim_matches('"').to_string())
            .collect()
    }

    /// A tree branch whose only change was this file ran the whole
    /// core suite as its gate. With filters on (a tree branch's gate) the core group runs its module
    /// alone; the hooks group claims all of `core/`, so it runs beside it.
    #[test]
    fn the_repository_s_map_narrows_a_model_adapter_change_to_its_module() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .unwrap();
        let map = match crate::tests_map::load(root) {
            crate::tests_map::MapState::Valid(map) => map,
            other => panic!("{}: {other:?}", crate::tests_map::MAP_FILE),
        };
        let changed = ["core/MODULE_MAP.md", "core/src/models/openai_compatible.rs"];
        let selection = select(&map, &paths(&changed), &all_fillable(&changed), true);
        assert!(!selection.full);
        let groups: Vec<&str> = selection.units.iter().map(|u| u.group.as_str()).collect();
        // The shell group builds the docs site, which reads the module map.
        assert_eq!(groups, ["core", "hooks", "shell"], "{:?}", selection.units);
        // The declared filter, the module map's built-in, the modules whose tests use `models`,
        // then the guards.
        let mut terms = vec!["test(/^models::/)".to_string(), MODULE_MAP_EXPR.to_string()];
        terms.extend(dependents("models").map(module_term));
        terms.extend(guard_terms());
        let expected: Vec<String> = terms.iter().map(|term| format!("({term})")).collect();
        assert_eq!(
            selection.units[0].argv.last(),
            Some(&expected.join(" | ")),
            "{:?}",
            selection.units[0].argv
        );
    }

    #[test]
    fn every_serial_a_filter_names_is_a_nextest_test_group() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .unwrap();
        let map = match crate::tests_map::load(root) {
            crate::tests_map::MapState::Valid(map) => map,
            other => panic!("{}: {other:?}", crate::tests_map::MAP_FILE),
        };
        let config = std::fs::read_to_string(root.join(".config/nextest.toml")).unwrap();
        let groups = nextest_groups(&config);
        for (name, group) in &map.tests.groups {
            for filter in &group.filters {
                if let Some(serial) = &filter.serial {
                    assert!(
                        groups.contains(serial),
                        "groups.{name}: serial `{serial}` is not a [test-groups.*] in .config/nextest.toml ({groups:?})"
                    );
                }
            }
        }
    }

    /// This repository's own map, read from the checkout the tests were compiled in. It must parse,
    /// and every tracked file must be accounted for: an unclaimed path is legal (it runs everything)
    /// but in this repository it means the map fell behind the tree.
    #[test]
    fn this_repository_map_claims_every_tracked_file() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(3)
            .unwrap();
        let map = match crate::tests_map::load(root) {
            crate::tests_map::MapState::Valid(map) => map,
            other => panic!("{}: {other:?}", crate::tests_map::MAP_FILE),
        };
        let output = std::process::Command::new("git")
            .args(["ls-files", "-z"])
            .current_dir(root)
            .output()
            .unwrap();
        assert!(output.status.success());
        let tracked: Vec<String> = String::from_utf8(output.stdout)
            .unwrap()
            .split('\0')
            .filter(|p| !p.is_empty())
            .map(str::to_string)
            .collect();
        let unclaimed = map.unclaimed(tracked.iter().map(String::as_str));
        assert!(
            unclaimed.is_empty(),
            "add these to a group or to no_test in {}: {unclaimed:?}",
            crate::tests_map::MAP_FILE
        );
    }
}

#[cfg(test)]
mod derived_filter_tests {
    use super::*;
    use crate::tests_map::parse;

    const GATED: &str = "version: 1
tests:
  groups:
    core:
      paths: [core/]
      command: whole
      select: bash scripts/gates.sh core --filter {filter}
      filters:
        - paths: [core/src/channels/**]
          expr: test(/^channels::/)
";

    /// The last argv word the `core` group runs for `changed`, with filters on.
    fn run_for(changed: &[&str]) -> String {
        let map = parse(GATED).unwrap();
        let changed: Vec<String> = changed.iter().map(|path| path.to_string()).collect();
        let fillable = changed.iter().cloned().collect();
        let selection = select(&map, &changed, &fillable, true);
        selection.units[0].argv.last().unwrap().clone()
    }

    /// `terms` followed by the guards, as the one `-E` word.
    fn union(terms: Vec<String>) -> String {
        let terms: Vec<String> = terms.into_iter().chain(guard_terms()).collect();
        let terms: Vec<String> = terms.iter().map(|term| format!("({term})")).collect();
        terms.join(" | ")
    }

    #[test]
    fn a_module_path_narrows_to_that_module_and_the_guards() {
        // No module's tests use `voice_router`.
        let expected = union(vec!["test(/^voice_router::/)".to_string()]);
        assert_eq!(run_for(&["core/src/voice_router.rs"]), expected);
        assert!(expected.contains("(test(/^test_wiring::/))"), "{expected}");
    }

    #[test]
    fn two_modules_give_the_union() {
        let expected = union(vec![
            "test(/^tree_overview::/)".to_string(),
            "test(/^voice_router::/)".to_string(),
        ]);
        let changed = ["core/src/voice_router.rs", "core/src/tree_overview/mod.rs"];
        assert_eq!(run_for(&changed), expected);
    }

    #[test]
    fn a_module_also_runs_the_tests_that_use_it() {
        // The `accounts` tests name `quota`.
        let run = run_for(&["core/src/quota.rs"]);
        for term in ["(test(/^quota::/))", "(test(/^accounts::/))"] {
            assert!(run.contains(term), "{run}");
        }
    }

    #[test]
    fn an_unmappable_path_widens_to_the_whole_group() {
        for path in [
            "core/src/main.rs",
            "core/src/lib.rs",
            "core/src/engines_descriptor.rs",
            "core/src/engines/adapters/codex/fleet.rs",
            "core/src/waiting/fixtures/items.json",
            "core/build.rs",
            "core/Cargo.toml",
            "core/migrations/0001_init.sql",
            "core/crates/nucleos-base/src/gate.rs",
            "core/tests/module_map.rs",
        ] {
            let changed = ["core/src/voice_router.rs", path];
            assert_eq!(run_for(&changed), "whole", "{path}");
        }
    }

    /// The tables spell the owner's notes module the way the core's own guard tolerates, and a
    /// reader gets the real name back: a change under that module must still pull in the tests of
    /// every module whose test code names it, and the guard list must still name real tests.
    #[test]
    fn the_notes_module_is_read_back_from_the_tables_under_its_real_name() {
        let real = expanded(NOTES_IN_CAPITALS);
        assert_eq!(real, "owner_notes");
        assert!(!TESTS_USE.contains(&real), "the raw table spells it out");
        assert!(
            !SOURCE_GUARDS.iter().any(|name| name.contains(&real)),
            "the raw guard list spells it out"
        );
        assert!(tests_use().contains(&format!("\n{real}:")));
        let mut users: Vec<&str> = dependents(&real).collect();
        users.sort_unstable();
        assert_eq!(users, ["brain_folders", "distill", "http", "knowledge"]);
        assert!(
            guard_terms()[1].contains(&format!("no_core_module_but_eight_mentions_{real}")),
            "{}",
            guard_terms()[1]
        );
    }

    /// A listed guard that is missing from the tree silently stops running in filtered gates, and
    /// a file or module that moved makes the derived filter wrong.
    #[test]
    fn the_tables_name_what_is_in_this_repository() {
        let src = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .join("src");
        let mut dirs = vec![src.clone()];
        let mut sources = String::new();
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    sources.push_str(&std::fs::read_to_string(path).unwrap());
                }
            }
        }
        for name in SOURCE_GUARDS {
            let name = expanded(name);
            assert!(sources.contains(&format!("fn {name}(")), "{name}");
        }
        for entry in UNMAPPABLE {
            assert!(src.join(entry).exists(), "{entry}");
        }
        let exists =
            |name: &str| src.join(name).is_dir() || src.join(format!("{name}.rs")).is_file();
        for line in tests_use().lines().filter(|line| !line.is_empty()) {
            let (user, uses) = line.split_once(':').unwrap();
            for module in uses.split_whitespace().chain([user]) {
                assert!(exists(module), "{module} in `{line}`");
            }
        }
    }
}
