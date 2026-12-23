//! The branches of the PreToolUse decision that read a node run's context fill: the hint in the
//! warn band and the forced split once the wrap limit is reached.

use super::*;
use crate::conductor::context::{Fill, allowed_for_node, handoff_path};

mod loop_warning;

/// Everything a node run is told on an allowed call: the warn-band hint, then the loop warning
/// (live mode only; in shadow it only records). Fail-open: what cannot be read is not said.
pub(super) async fn hints(
    state: &AppState,
    run_id: i64,
    tool_name: &str,
    tool_input: &Value,
) -> Vec<String> {
    let mut parts: Vec<String> = warn_hint(state, run_id).await.into_iter().collect();
    parts.extend(loop_warning::loop_advisory(state, run_id, tool_name, tool_input).await);
    parts
}
/// The context verdict of the node a run works for, `None` for a run without a node and when the
/// verdict cannot be read (fail open: a read error must not stop a run, and the next call asks
/// again). The limits come from the run's own `speed.yaml`; the model-window cap is not applied
/// because the hook does not know the run's model.
async fn node_verdict(
    state: &AppState,
    run_id: i64,
) -> Option<crate::conductor::context::NodeRunVerdict> {
    use crate::conductor::context::{
        NodeRunVerdict, limits, limits_from_speed_yaml, verdict_against,
    };
    // The run row and its node come from the per-run cache (`run_cache`): the fill may be up to
    // `run_cache::TTL` old, the one column here that moves while the run works.
    let in_flight = run_cache::in_flight(state, run_id);
    let facts = match run_cache::run_facts(state, run_id, in_flight).await {
        Ok(Some(facts)) => facts,
        Ok(None) => return None,
        Err(error) => {
            tracing::warn!(run_id, %error, "pretooluse-decision: could not read the node's context verdict");
            return None;
        }
    };
    let node = facts.node.as_ref()?;
    let yaml = facts.cwd.as_deref().and_then(|cwd| {
        std::fs::read_to_string(Path::new(cwd).join(".nucleos/workflow/speed.yaml")).ok()
    });
    let limits = match &yaml {
        Some(yaml) => limits_from_speed_yaml(yaml, &node.kind),
        None => limits(&node.kind),
    };
    Some(NodeRunVerdict {
        fill: verdict_against(&limits, facts.context_fill),
        node_id: node.id.clone(),
        root_id: node.root_id.clone(),
        kind: node.kind.clone(),
        project_id: node.project_id.clone(),
    })
}

/// The sentence a tree run gets instead of a park nobody would ever answer.
pub(super) const TREE_RUN_CANNOT_WAIT_FOR_APPROVAL: &str = "this run belongs to an autonomous tree job, so it cannot wait for an approval nobody will \
     answer, and nothing is waiting on one. Retry first: edit files with the Edit or Write \
     tool instead of shell redirects, and run one simple command per call (no `cd &&` chains). \
     Close the node as blocked only if no permitted route exists, and give the reason.";

/// Whether the run works for a node of a tree job (a branch node bound to the job, or the job's
/// root). Such a run is refused rather than parked: nothing answers a tree run's park, and
/// `reconcile_running` reads it as live, so the tree would hang holding a slot. Fails closed: an
/// error or a missing row answers `false` and the run parks as before.
pub(super) async fn is_tree_run(state: &AppState, run_id: i64) -> bool {
    let answer: Option<i64> = sqlx::query_scalar(
        "SELECT 1 FROM work_nodes n
         WHERE n.run_id = ?
           AND (n.tree_job_id IS NOT NULL
                OR EXISTS (SELECT 1 FROM tree_jobs t WHERE t.root_node_id = n.id))
         LIMIT 1",
    )
    .bind(run_id.to_string())
    .fetch_optional(&state.pool)
    .await
    .unwrap_or(None);
    answer.is_some()
}

/// The sentence a conflict resolver run gets instead of a park nobody would answer in time.
pub(super) const RESOLVER_RUN_CANNOT_WAIT_FOR_APPROVAL: &str = "this run resolves a merge conflict unattended, so it cannot wait for an approval and nothing      is waiting on one. Edit conflicted files with the Edit tool, not shell heredocs or `sed -i`,      and run one simple command at a time inside this worktree. If the action is truly needed, stop      and say why in your final message.";

/// Whether the run is the resolver of an escalated merge. Fails closed like `is_tree_run`.
pub(super) async fn is_resolution_run(state: &AppState, run_id: i64) -> bool {
    let answer: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM vcs_requests WHERE resolution_run_id = ? LIMIT 1")
            .bind(run_id)
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
    answer.is_some()
}

/// The sentence a verify-wake continuation gets instead of a park nobody would ever answer.
pub(super) const VERIFY_WAKE_RUN_CANNOT_WAIT_FOR_APPROVAL: &str = "this run only delivers the verdict of a verification to a finished run, so nobody is watching it and it cannot wait for an approval. Act on the verdict with the tools already permitted, or say in your final message what is left undone.";

/// Whether the run is the continuation a verify wake started (`verify_wakes.child_run_id`). It
/// resumes a run that has already ended, often in a tree that is gone, so a park would sit for a
/// person nobody asked. Fails closed like `is_tree_run`.
pub(super) async fn is_verify_wake_run(state: &AppState, run_id: i64) -> bool {
    let answer: Option<i64> =
        sqlx::query_scalar("SELECT 1 FROM verify_wakes WHERE child_run_id = ? LIMIT 1")
            .bind(run_id)
            .fetch_optional(&state.pool)
            .await
            .unwrap_or(None);
    answer.is_some()
}

/// What a node run in its warn band is told, so it splits before the hard limit refuses every
/// other tool. `None` for a run without a node or below the warn band.
pub(super) async fn warn_hint(state: &AppState, run_id: i64) -> Option<String> {
    match node_verdict(state, run_id).await {
        // A leaf opens no branches, so only an orchestrator is told it may split the rest.
        Some(v) if v.fill == Fill::Warn && matches!(v.kind.as_str(), "orchestrator" | "root") => {
            Some(
                "Your context is filling up. Finish the step in hand, then write your handoff and \
                 close the node (node_close), or split the rest into child nodes, before the \
                 hard limit refuses every other tool."
                    .to_owned(),
            )
        }
        Some(v) if v.fill == Fill::Warn => Some(
            "Your context is filling up. Finish the step in hand, then write your handoff and \
             close the node (node_close) before the hard limit refuses every other tool. If \
             the work is not finished, say so in the handoff."
                .to_owned(),
        ),
        _ => None,
    }
}

/// The forced split. A run behind a work node whose context reached its wrap limit
/// may do nothing but wind the node down: `allowed_for_node` names what is left (closing or
/// updating the node, writing its own handoff, and opening a child for an orchestrator). It
/// answers before the classifier, so a refusal never terminates the run or mints a proposal, and
/// the allowed calls do not depend on the run's mode. A run with no node, or a fill not yet
/// measured, is not touched: `None` means fall through to the rules that follow.
pub(super) async fn wind_down_decision(
    state: &AppState,
    payload: &PreToolUsePayload,
    run_id: i64,
) -> Option<Json<Decision>> {
    let node = node_verdict(state, run_id).await?;
    if !matches!(node.fill, Fill::Wrap | Fill::Block) {
        return None;
    }
    let own_handoff = state
        .machine_config_root
        .as_deref()
        .zip(node.project_id.as_deref())
        .and_then(|(root, project)| crate::project::state::dir(root, project))
        .map(|dir| handoff_path(&dir, &node.root_id, &node.node_id));
    Some(
        if allowed_for_node(
            &payload.tool_name,
            &payload.tool_input,
            &node.kind,
            own_handoff.as_deref(),
        ) {
            Json(Decision {
                decision: "allow".to_owned(),
                reason: "a node over its context limit may still wind itself down".to_owned(),
            })
        } else {
            Json(Decision {
                decision: "deny".to_owned(),
                reason: "this node's context is full: write your handoff and close the node \
                         (node_close), or open child nodes if you orchestrate; nothing else is \
                         allowed"
                    .to_owned(),
            })
        },
    )
}

/// Whether `tool` is a Write/Edit whose target is exactly `own_report`. An exact path match: no
/// other file under the state dir, and no other node's report, passes. Reuses `allowed_for_node`
/// for the path comparison (it reads the `Write` spelling of the input).
fn writes_own_report(tool: &str, input: &Value, kind: &str, own_report: Option<&Path>) -> bool {
    matches!(tool, "Write" | "Edit") && allowed_for_node("Write", input, kind, own_report)
}

/// Lets a tree node write its own handoff report, at any context fill. The report lives in the
/// project's state dir, outside the worktree, where the classifier refuses a write outside the cwd
/// and the node scope fence knows nothing of it. `None` for any other tool, a run without a node,
/// and any other path: those fall through to the rules that follow.
pub(super) async fn own_report_decision(
    state: &AppState,
    payload: &PreToolUsePayload,
    run_id: i64,
) -> Option<Json<Decision>> {
    if !matches!(payload.tool_name.as_str(), "Write" | "Edit") {
        return None;
    }
    let node = node_verdict(state, run_id).await?;
    let own_report = state
        .machine_config_root
        .as_deref()
        .zip(node.project_id.as_deref())
        .and_then(|(root, project)| crate::project::state::dir(root, project))
        .map(|dir| handoff_path(&dir, &node.root_id, &node.node_id));
    writes_own_report(
        &payload.tool_name,
        &payload.tool_input,
        &node.kind,
        own_report.as_deref(),
    )
    .then(|| {
        Json(Decision {
            decision: "allow".to_owned(),
            reason: "a node may write its own handoff report".to_owned(),
        })
    })
}

/// Whether `run_id` is bound to a node of a docs-layer branch, whose writes are fenced to its
/// declared paths. A failed lookup answers `true`: the stricter reading.
pub(super) async fn is_docs_node(state: &AppState, run_id: i64) -> bool {
    match sqlx::query_scalar::<_, i64>(
        "SELECT 1
         FROM work_nodes n
         JOIN tree_jobs j ON j.id = n.tree_job_id
         WHERE n.run_id = ?
           AND EXISTS (
               SELECT 1 FROM json_each(j.manifest, '$.branches') b
               WHERE json_extract(b.value, '$.layer') = 'docs'
                 AND json_extract(b.value, '$.node_id') = n.id
           )
         LIMIT 1",
    )
    .bind(run_id.to_string())
    .fetch_optional(&state.pool)
    .await
    {
        Ok(found) => found.is_some(),
        Err(error) => {
            tracing::warn!(run_id, %error, "pretooluse-decision: could not look up docs node");
            true
        }
    }
}

/// Restricts a docs branch to declared writes and shell actions that alter its checkout. This is
/// before the classifier so a refusal is immediate rather than an approval a tree run cannot answer.
pub(super) async fn docs_write_decision(
    state: &AppState,
    payload: &PreToolUsePayload,
    run_id: i64,
    cwd: Option<&Path>,
) -> Option<Json<Decision>> {
    let is_write = crate::governance::classifier::WRITE_TOOLS.contains(&payload.tool_name.as_str());
    let is_shell = matches!(payload.tool_name.as_str(), "Bash" | "PowerShell");
    if !is_write && !is_shell {
        return None;
    }

    // The JSON predicate leaves ordinary and code branch runs at one indexed node lookup. Only a
    // matching docs node pays to deserialize its manifest and inspect its declared paths.
    let docs_node: Option<(String, String)> = match sqlx::query_as(
        "SELECT n.id, j.manifest
         FROM work_nodes n
         JOIN tree_jobs j ON j.id = n.tree_job_id
         WHERE n.run_id = ?
           AND EXISTS (
               SELECT 1 FROM json_each(j.manifest, '$.branches') b
               WHERE json_extract(b.value, '$.layer') = 'docs'
                 AND json_extract(b.value, '$.node_id') = n.id
           )
         LIMIT 1",
    )
    .bind(run_id.to_string())
    .fetch_optional(&state.pool)
    .await
    {
        Ok(docs_node) => docs_node,
        Err(error) => {
            tracing::warn!(run_id, %error, "pretooluse-decision: could not look up docs node");
            return Some(docs_write_deny(&[]));
        }
    };
    let (node_id, manifest) = docs_node?;
    let manifest: crate::tree_job::model::Manifest = match serde_json::from_str(&manifest) {
        Ok(manifest) => manifest,
        Err(error) => {
            tracing::warn!(run_id, %error, "pretooluse-decision: could not read docs manifest");
            return Some(docs_write_deny(&[]));
        }
    };
    let docs_branch = manifest.branches.values().find(|branch| {
        branch.layer == "docs" && branch.node_id.as_deref() == Some(node_id.as_str())
    });
    let Some(docs_branch) = docs_branch else {
        return Some(docs_write_deny(&[]));
    };

    if is_shell {
        let command = payload.tool_input.get("command").and_then(Value::as_str)?;
        if docs_shell_changes_checkout(command, cwd, &payload.tool_name) {
            return Some(docs_shell_deny());
        }
        return None;
    }

    // A docs branch writes its declared files into the project's state directory, outside the
    // checkout, so an absolute path under it is mapped back to the `<state_dir>/...` spelling the
    // manifest declares.
    let state_dir = crate::agents::prefix::state_dir_for(Path::new(&manifest.project_root));
    let paths: Vec<Option<String>> = ["file_path", "notebook_path"]
        .iter()
        .filter_map(|key| payload.tool_input.get(*key).and_then(Value::as_str))
        .map(|path| docs_relative_path(path, cwd, state_dir.as_deref()))
        .collect();
    let allowed = !paths.is_empty()
        && paths.iter().all(|path| {
            path.as_deref().is_some_and(|path| {
                crate::tree_job::docs_paths::is_allowed_docs_path(path)
                    && docs_branch
                        .paths
                        .iter()
                        .any(|glob| crate::tree_job::docs_paths::owns(glob, path))
            })
        });
    if !allowed {
        return Some(docs_write_deny(&docs_branch.paths));
    }
    // A declared state_dir file lies outside the workspace, where the node scope fence and the
    // classifier below cannot answer for a tree run, so the hook allows it itself.
    let into_state_dir = paths.iter().all(|path| {
        path.as_deref()
            .is_some_and(|path| path.starts_with(STATE_DIR_PREFIX))
    });
    into_state_dir.then(|| {
        Json(Decision {
            decision: "allow".to_owned(),
            reason: "a docs branch may write its declared state_dir files".to_owned(),
        })
    })
}

/// The spelling of a path inside the project's state directory, as a docs manifest declares it.
const STATE_DIR_TOKEN: &str = "<state_dir>";
const STATE_DIR_PREFIX: &str = "<state_dir>/";

fn docs_shell_deny() -> Json<Decision> {
    Json(Decision {
        decision: "deny".to_owned(),
        reason: "docs branches may not change the main checkout through the shell".to_owned(),
    })
}

fn docs_shell_changes_checkout(command: &str, cwd: Option<&Path>, tool_name: &str) -> bool {
    let shell = crate::governance::classifier::shell_for(tool_name);
    match shell {
        crate::command_reader::Shell::Posix => match crate::command_reader::parse(command, shell) {
            crate::command_reader::Parsed::Commands(commands) => commands
                .iter()
                .any(|command| docs_segment_changes_checkout(&command.text, cwd, shell)),
            crate::command_reader::Parsed::Unreadable(_) => true,
        },
        crate::command_reader::Shell::PowerShell => {
            match crate::command_reader::read(command, shell) {
                crate::command_reader::Reading::Sequence(segments) => segments
                    .into_iter()
                    .any(|segment| docs_segment_changes_checkout(segment, cwd, shell)),
                crate::command_reader::Reading::Unreadable(_) => true,
            }
        }
    }
}

fn docs_segment_changes_checkout(
    segment: &str,
    cwd: Option<&Path>,
    shell: crate::command_reader::Shell,
) -> bool {
    let inner = heavy_wrapper_inner(segment).unwrap_or(segment);
    docs_git_changes_index_or_history(inner)
        || docs_program_writes_files(inner)
        || (!docs_workspace_navigation_or_creation(inner)
            && crate::governance::classifier::lands_inside_the_workspace(inner, cwd, shell)
            && !crate::governance::classifier::checks_formatting_without_writing(inner))
}

fn docs_workspace_navigation_or_creation(segment: &str) -> bool {
    crate::governance::classifier::split_first_token(segment).is_some_and(|(program, _)| {
        ["cd", "chdir", "set-location", "mkdir", "md"]
            .iter()
            .any(|name| program.eq_ignore_ascii_case(name))
    })
}

/// This guard only refuses. It may therefore inspect a mutable in-checkout `heavy.py` wrapper,
/// unlike the general classifier, which cannot trust it when deciding to allow a command.
pub(super) fn docs_heavy_wrapper_inner(segment: &str) -> Option<&str> {
    heavy_wrapper_inner(segment)
}

/// Same guard under the name the leaf-test helpers use.
pub(super) fn heavy_wrapper_inner(segment: &str) -> Option<&str> {
    let (program, rest) = crate::governance::classifier::split_first_token(segment)?;
    let program = std::path::Path::new(&program)
        .file_name()?
        .to_string_lossy()
        .to_ascii_lowercase();
    if !(program.starts_with("python") || program == "py") {
        return None;
    }
    let (script, rest) = crate::governance::classifier::split_first_token(rest)?;
    if !crate::governance::classifier::path_has_suffix(
        &script.replace('\\', "/"),
        "scripts/heavy.py",
    ) {
        return None;
    }
    crate::governance::classifier::heavy_wrapper_arguments(rest)
}

fn docs_git_changes_index_or_history(segment: &str) -> bool {
    let mut words = crate::governance::classifier::shell_words(segment).into_iter();
    // `env` and `command` run the next word; `git.exe` and `/usr/bin/git` are git.
    let mut program = words.next();
    while program
        .as_deref()
        .is_some_and(|word| ["env", "command"].contains(&word.to_ascii_lowercase().as_str()))
    {
        program = words.next();
    }
    let is_git = program.as_deref().is_some_and(|word| {
        let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
        let name = name.to_ascii_lowercase();
        name == "git" || name == "git.exe"
    });
    if !is_git {
        return false;
    }
    while let Some(word) = words.next() {
        if word.eq_ignore_ascii_case("-c") {
            // An alias can spell any subcommand, so one given on the line is refused outright.
            if words
                .next()
                .is_some_and(|value| value.to_ascii_lowercase().starts_with("alias."))
            {
                return true;
            }
        } else if [
            "-C",
            "--config-env",
            "--git-dir",
            "--work-tree",
            "--namespace",
        ]
        .iter()
        .any(|option| word.eq_ignore_ascii_case(option))
        {
            let _ = words.next();
        } else if !word.starts_with('-') {
            return [
                "add",
                "commit",
                "checkout",
                "restore",
                "switch",
                "reset",
                "rm",
                "mv",
                "clean",
                "stash",
                "merge",
                "rebase",
                "cherry-pick",
                "apply",
            ]
            .iter()
            .any(|name| word.eq_ignore_ascii_case(name));
        }
    }
    false
}

/// A plain file-writing program (`cp`, `touch`...): a docs run writes with Write/Edit, not these.
fn docs_program_writes_files(segment: &str) -> bool {
    let words = crate::governance::classifier::shell_words(segment);
    words.first().is_some_and(|program| {
        let name = program.rsplit(['/', '\\']).next().unwrap_or(program);
        let name = name.to_ascii_lowercase();
        [
            "cp", "mv", "touch", "rm", "install", "ln", "tee", "truncate",
        ]
        .contains(&name.as_str())
    })
}

fn docs_write_deny(paths: &[String]) -> Json<Decision> {
    let declared = if paths.is_empty() {
        "the declared docs paths".to_owned()
    } else {
        paths.join(", ")
    };
    Json(Decision {
        decision: "deny".to_owned(),
        reason: format!(
            "docs branches may write only declared paths ({declared}), each by its absolute path under `<state_dir>` and with Write/Edit, not the shell; close the node blocked if you need another path"
        ),
    })
}

/// Returns a lexical path relative to the checkout root, or `<state_dir>/<rest>` for an absolute
/// path under the project's state directory. The docs policy must not resolve a traversal before
/// checking it, because a spelling that leaves and re-enters the checkout (or the state directory)
/// is not a declared docs path. The `<state_dir>` token itself is never valid input: spelled as a
/// path it would name a directory of that name inside the checkout.
fn docs_relative_path(path: &str, cwd: Option<&Path>, state_dir: Option<&Path>) -> Option<String> {
    let cwd = cwd?;
    let path = path.replace('\\', "/");
    let cwd = cwd.to_string_lossy().replace('\\', "/");
    let absolute = crate::governance::classifier::is_absolute_path(&path);
    let path = docs_clean_path(&path)?;
    let cwd = docs_clean_path(&cwd)?;
    if absolute {
        let state_dir =
            state_dir.and_then(|dir| docs_clean_path(&dir.to_string_lossy().replace('\\', "/")));
        if let Some(rest) = state_dir
            .as_deref()
            .and_then(|dir| strip_root_prefix(&path, dir, cfg!(windows)))
        {
            return Some(format!("{STATE_DIR_PREFIX}{rest}"));
        }
        let relative = strip_root_prefix(&path, &cwd, cfg!(windows))?;
        (!names_state_dir_token(relative)).then(|| relative.to_owned())
    } else {
        (!names_state_dir_token(&path)).then_some(path)
    }
}

/// Whether a cleaned checkout-relative path starts with the literal `<state_dir>` segment.
fn names_state_dir_token(relative: &str) -> bool {
    relative.split('/').next() == Some(STATE_DIR_TOKEN)
}

/// Whether `path` names a file under the retired `.ai/` directory at one of `roots` (the run's
/// checkout and the project's main checkout). Backslashes read as slashes, and the path is cleaned
/// lexically: a `..` that stays inside is resolved, one that climbs above the start is not a match.
/// Only the root `.ai` counts, never a nested `x/.ai` nor a lookalike such as `.aix`. On Windows a
/// verbatim `\\?\` prefix is dropped first, and the segment is compared with the trailing dots and
/// spaces Win32 strips trimmed off, case-insensitively.
fn names_legacy_ai_dir(path: &str, roots: &[std::path::PathBuf]) -> bool {
    let path = strip_verbatim_prefix(path.replace('\\', "/"));
    let absolute = crate::governance::classifier::is_absolute_path(&path);
    let Some(path) = resolve_clean_path(&path) else {
        return false;
    };
    let under_ai = |relative: &str| {
        let mut segments = relative.split('/');
        let first = segments.next().unwrap_or_default();
        let is_ai = if cfg!(windows) {
            first
                .trim_end_matches(['.', ' '])
                .eq_ignore_ascii_case(".ai")
        } else {
            first == ".ai"
        };
        is_ai && segments.next().is_some()
    };
    if !absolute {
        // A relative path is taken from each root alike, so the root itself does not matter.
        return !roots.is_empty() && under_ai(&path);
    }
    roots.iter().any(|root| {
        resolve_clean_path(&strip_verbatim_prefix(
            root.to_string_lossy().replace('\\', "/"),
        ))
        .and_then(|root| strip_root_prefix(&path, &root, cfg!(windows)).map(under_ai))
        .unwrap_or(false)
    })
}

/// Drops a Windows verbatim prefix from a slash-separated path: `//?/C:/x` becomes `C:/x` and
/// `//?/UNC/server/share` becomes `//server/share`. Any other path, and every path off Windows,
/// is returned unchanged.
fn strip_verbatim_prefix(path: String) -> String {
    if !cfg!(windows) {
        return path;
    }
    let Some(rest) = path.strip_prefix("//?/") else {
        return path;
    };
    match rest.get(..4) {
        Some(unc) if unc.eq_ignore_ascii_case("UNC/") => format!("//{}", &rest[4..]),
        _ => rest.to_owned(),
    }
}

/// A lexical clean that resolves `..` against the segments before it. `None` when a `..` climbs
/// above the first segment or nothing is left. The leading `/` is dropped, as `docs_clean_path`
/// does, so the result compares only with another path cleaned the same way.
fn resolve_clean_path(path: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => continue,
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// Refuses a Write/Edit under the project's retired `.ai/` directory, pointing at `<state_dir>`.
/// `None` for any other tool and for a run not in flight (no `cwd`): fail-open, like the node
/// scope fence.
pub(super) fn legacy_ai_write_decision(
    payload: &PreToolUsePayload,
    cwd: Option<&Path>,
) -> Option<Json<Decision>> {
    let tool = payload.tool_name.as_str();
    if !crate::governance::classifier::WRITE_TOOLS.contains(&tool) && tool != "MultiEdit" {
        return None;
    }
    let cwd = cwd?;
    let project_root = crate::agents::prefix::project_root_from(cwd);
    // The cwd is a root only when it is a checkout of its own (or nothing better is known): a run
    // in `<root>/core` writing `.ai/x.md` writes `core/.ai`, not the root's `.ai`.
    let mut roots = Vec::new();
    if project_root.is_none() || cwd.join(".git").exists() {
        roots.push(cwd.to_path_buf());
    }
    if let Some(root) = &project_root {
        roots.push(root.clone());
    }
    let cwd_text = cwd.to_string_lossy().replace('\\', "/");
    let hits = ["file_path", "notebook_path"]
        .iter()
        .filter_map(|key| payload.tool_input.get(*key).and_then(Value::as_str))
        .any(|path| {
            // A relative path is the cwd's: join it there, so the roots judge one absolute path.
            let path = path.replace('\\', "/");
            if crate::governance::classifier::is_absolute_path(&path) {
                names_legacy_ai_dir(&path, &roots)
            } else {
                names_legacy_ai_dir(
                    &format!("{}/{path}", cwd_text.trim_end_matches('/')),
                    &roots,
                )
            }
        });
    if !hits {
        return None;
    }
    let state_dir = crate::agents::prefix::state_dir_for(project_root.as_deref().unwrap_or(cwd));
    let resolved = state_dir
        .map(|dir| format!(" ({})", dir.to_string_lossy()))
        .unwrap_or_default();
    Some(Json(Decision {
        decision: "deny".to_owned(),
        reason: format!(
            "`.ai/` is the retired agent-material layout and takes no new writes. Write plans, specs, notes, spikes and handoffs under `{STATE_DIR_TOKEN}`{resolved} instead"
        ),
    }))
}

fn strip_root_prefix<'a>(path: &'a str, root: &str, case_insensitive: bool) -> Option<&'a str> {
    let prefix = format!("{}/", root.trim_end_matches('/'));
    let candidate = path.get(..prefix.len())?;
    let matches = if case_insensitive {
        candidate.eq_ignore_ascii_case(&prefix)
    } else {
        candidate == prefix
    };
    matches.then(|| &path[prefix.len()..])
}

fn docs_clean_path(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => continue,
            ".." => return None,
            _ => parts.push(part),
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// The most bytes the whole stored `tool_input` of a refused call may take in `shadow_decisions`.
const FENCE_INPUT_BYTES: usize = 2048;

/// The most bytes one value takes, JSON-escaped, once the input has to be cut.
const FENCE_VALUE_BYTES: usize = 512;

/// The keys that say which call it was: they go in first when the input has to be cut.
const FENCE_IDENTITY_KEYS: [&str; 6] = [
    "file_path",
    "notebook_path",
    "path",
    "command",
    "pattern",
    "url",
];

/// The `reason` a fence refusal is stored under: the marker, not the sentence the run was told.
pub(super) const NODE_SCOPE_REASON: &str = "node_scope";

/// `stored` (the row's redacted JSON) within `FENCE_INPUT_BYTES`, still JSON. One that already fits
/// is kept as it is. A cut one is marked `_truncated` and holds as many entries as fit, the identity
/// keys first; an input that is not an object keeps the two ends of its text under `_input`.
fn capped_for_fence(stored: String) -> String {
    if stored.len() <= FENCE_INPUT_BYTES {
        return stored;
    }
    let mut kept = serde_json::Map::new();
    kept.insert("_truncated".to_owned(), Value::Bool(true));
    match serde_json::from_str::<Value>(&stored) {
        Ok(Value::Object(input)) => {
            let identity = FENCE_IDENTITY_KEYS
                .iter()
                .filter_map(|key| input.get_key_value(*key));
            let others = input.iter().filter(|(key, _)| {
                key.as_str() != "_truncated" && !FENCE_IDENTITY_KEYS.contains(&key.as_str())
            });
            // The size of `kept` serialized, counted entry by entry.
            let mut size = r#"{"_truncated":true}"#.len();
            for (key, value) in identity.chain(others) {
                let value = match value {
                    Value::String(text) => Value::String(cut_for_fence(text)),
                    nested @ (Value::Array(_) | Value::Object(_)) => {
                        let text = nested.to_string();
                        if text.len() <= FENCE_VALUE_BYTES {
                            nested.clone()
                        } else {
                            Value::String(cut_for_fence(&text))
                        }
                    }
                    scalar => scalar.clone(),
                };
                // `,"key":value`
                let entry =
                    Value::from(key.as_str()).to_string().len() + value.to_string().len() + 2;
                if size + entry <= FENCE_INPUT_BYTES {
                    size += entry;
                    kept.insert(key.clone(), value);
                }
            }
        }
        _ => {
            kept.insert("_input".to_owned(), Value::String(cut_for_fence(&stored)));
        }
    }
    Value::Object(kept).to_string()
}

/// `text` cut until it takes at most `FENCE_VALUE_BYTES` as a JSON string: escapes and multi-byte
/// characters count for what they weigh.
fn cut_for_fence(text: &str) -> String {
    let mut chars = FENCE_VALUE_BYTES;
    loop {
        let cut = crate::judge::trim_two_thirds(text, chars);
        if Value::from(cut.as_str()).to_string().len() <= FENCE_VALUE_BYTES {
            return cut;
        }
        chars = chars * 3 / 4;
    }
}

/// Records the call the node scope fence refused as a `deny` row of `shadow_decisions`, so the
/// refusal is read back with the call that caused it. Fail-open: the row is queued for the batched
/// telemetry writer and nothing about the answer the hook gives depends on it.
pub(super) async fn record_fence_refusal(
    state: &AppState,
    run_id: i64,
    payload: &PreToolUsePayload,
) {
    let classification = crate::governance::classifier::Classification {
        decision: Decision {
            decision: "deny".to_owned(),
            reason: NODE_SCOPE_REASON.to_owned(),
        },
        action_class: "node-scope",
        reason: NODE_SCOPE_REASON.to_owned(),
        culprit: None,
        segments: Vec::new(),
    };
    let mut row = crate::governance::shadow::DecisionRow::new(
        run_id,
        &payload.tool_name,
        &payload.tool_input,
        &classification,
        state.github.policy.digest(),
    );
    // Cut after `new`, whose redaction can lengthen a string.
    row.tool_input = capped_for_fence(row.tool_input);
    // Queued for the telemetry writer: the refusal does not wait for the database.
    crate::telemetry_writer::writer_for(&state.pool)
        .decision(row, false)
        .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn docs_run_case_insensitive_absolute_path_preserves_declared_file_case() {
        let path = "C:/STATE/specs/README.md";
        let relative = strip_root_prefix(path, "c:/state", true).expect("path below root");

        assert_eq!(relative, "specs/README.md");
        assert!(crate::tree_job::docs_paths::owned_glob_matches(
            "<state_dir>/specs/README.md",
            &format!("{STATE_DIR_PREFIX}{relative}"),
        ));
    }

    #[test]
    fn a_bare_directory_owned_path_allows_writes_below_it_only() {
        use crate::tree_job::docs_paths::owns;
        assert!(owns("shell", "shell/src/a.tsx"));
        assert!(owns(
            "sidecars/browser/",
            "sidecars/browser/chrome/fence.go"
        ));
        assert!(!owns("shell", "shell2/x.ts"));
        assert!(!owns("shell", "shell/../core/x.rs"));
    }

    /// The forced split reads only the run's node and `runs.context_fill`, never the engine, so a
    /// Codex run over its wrap limit is refused everything but the wind-down tools exactly like a
    /// Claude run. The fill is the one the Codex rollout mirror writes while the run works.
    #[tokio::test]
    async fn wind_down_denies_tools_over_the_ceiling_for_a_codex_run() {
        let state = nucleos_core::channels::testkit::state().await;
        let run_id = sqlx::query(
            "INSERT INTO runs (prompt, status, mode, project_id, cwd, created_at, context_fill, model)
             VALUES ('x', 'running', 'worktree', 'p', 'C:\\work\\repo', '2026-10-30T00:00:00Z',
                     125000, 'gpt-5.6-terra')",
        )
        .execute(&state.pool)
        .await
        .unwrap()
        .last_insert_rowid();
        let task =
            tokio::spawn(async { tokio::time::sleep(std::time::Duration::from_secs(60)).await });
        state
            .run_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(run_id, task.abort_handle());
        sqlx::query(
            "INSERT INTO work_nodes
               (id, project_id, root_id, depth, kind, title, goal, status, run_id, created_at,
                updated_at)
             VALUES ('n-codex', 'p', 'r-codex', 1, 'leaf', 't', 'g', 'running', ?,
                '2026-10-30T00:00:00Z', '2026-10-30T00:00:00Z')",
        )
        .bind(run_id.to_string())
        .execute(&state.pool)
        .await
        .unwrap();
        let call = |tool: &str, input: Value| PreToolUsePayload {
            run_id,
            tool_name: tool.to_owned(),
            tool_input: input,
            agent_id: None,
            agent_type: None,
            subagent: false,
        };
        let Json(denied) = wind_down_decision(
            &state,
            &call(
                "Edit",
                serde_json::json!({
                    "file_path": "C:\\work\\repo\\src\\lib.rs",
                    "old_string": "a",
                    "new_string": "b",
                }),
            ),
            run_id,
        )
        .await
        .expect("a wrapped node run is answered by the forced split");
        assert_eq!(denied.decision, "deny", "{}", denied.reason);
        assert!(denied.reason.contains("handoff"), "{}", denied.reason);
        let Json(allowed) = wind_down_decision(
            &state,
            &call(
                "mcp__nucleos__node_close",
                serde_json::json!({"outcome": "handoff"}),
            ),
            run_id,
        )
        .await
        .expect("closing the node is answered too");
        assert_eq!(allowed.decision, "allow", "{}", allowed.reason);
    }

    /// The hook looks a node up by run id on every tool call; that lookup must be an index search.
    #[tokio::test]
    async fn node_lookup_by_run_id_uses_an_index() {
        let pool = crate::testdb::fresh_pool().await;
        let plan: Vec<(i64, i64, i64, String)> =
            sqlx::query_as("EXPLAIN QUERY PLAN SELECT id FROM work_nodes WHERE run_id = ?")
                .bind("1")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert!(
            plan.iter().any(|row| row.3.contains("USING INDEX")),
            "no index on work_nodes.run_id: {plan:?}"
        );
    }

    #[test]
    fn docs_relative_path_maps_an_absolute_state_dir_path_to_the_token() {
        let cwd = Some(Path::new("/repo"));
        let state_dir = Some(Path::new("/state"));

        assert_eq!(
            docs_relative_path("/state/notes/x.md", cwd, state_dir).as_deref(),
            Some("<state_dir>/notes/x.md")
        );
        assert_eq!(
            docs_relative_path("\\state\\notes\\x.md", cwd, state_dir).as_deref(),
            Some("<state_dir>/notes/x.md")
        );
        // An absolute path in the checkout keeps the checkout-relative spelling.
        assert_eq!(
            docs_relative_path("/repo/docs/x.md", cwd, state_dir).as_deref(),
            Some("docs/x.md")
        );
        // Without a known state_dir an outside absolute path maps to nothing.
        assert_eq!(docs_relative_path("/state/notes/x.md", cwd, None), None);
    }

    #[test]
    fn docs_relative_path_refuses_the_token_spelled_relatively() {
        let cwd = Some(Path::new("/repo"));

        for state_dir in [Some(Path::new("/state")), None] {
            assert_eq!(
                docs_relative_path("<state_dir>/notes/x.md", cwd, state_dir),
                None
            );
            assert_eq!(
                docs_relative_path("./<state_dir>/notes/x.md", cwd, state_dir),
                None
            );
        }
    }

    #[test]
    fn docs_relative_path_refuses_state_dir_traversal() {
        let cwd = Some(Path::new("/repo"));
        let state_dir = Some(Path::new("/state"));

        assert_eq!(
            docs_relative_path("/state/notes/../memory.md", cwd, state_dir),
            None
        );
        assert_eq!(docs_relative_path("/state/../x", cwd, state_dir), None);
    }

    fn write_payload(tool: &str, path: &str) -> PreToolUsePayload {
        PreToolUsePayload {
            run_id: 1,
            tool_name: tool.to_owned(),
            tool_input: serde_json::json!({"file_path": path, "content": "x"}),
            agent_id: None,
            agent_type: None,
            subagent: false,
        }
    }

    #[test]
    fn a_node_may_write_only_its_own_report() {
        let state_dir = Path::new("/state/projects/p1");
        let own = handoff_path(state_dir, "root-1", "node-a");
        let input = |path: &Path| serde_json::json!({"file_path": path.to_string_lossy()});

        for kind in ["leaf", "orchestrator"] {
            for tool in ["Write", "Edit"] {
                assert!(
                    writes_own_report(tool, &input(&own), kind, Some(&own)),
                    "{kind} {tool} must reach its own report"
                );
            }
        }
        // Another node's report, under the same root or another.
        for other in [
            handoff_path(state_dir, "root-1", "node-b"),
            handoff_path(state_dir, "root-2", "node-a"),
        ] {
            assert!(!writes_own_report(
                "Write",
                &input(&other),
                "leaf",
                Some(&own)
            ));
        }
        // A sibling file in the same directory, and a traversal back to the report.
        let sibling = own.with_file_name("notes.md");
        assert!(!writes_own_report(
            "Write",
            &input(&sibling),
            "leaf",
            Some(&own)
        ));
        let dotdot = state_dir.join("nodes/root-1/x/../node-a.md");
        assert!(!writes_own_report(
            "Write",
            &input(&dotdot),
            "leaf",
            Some(&own)
        ));
        // Any other tool, and a node whose state dir is unknown.
        assert!(!writes_own_report("Read", &input(&own), "leaf", Some(&own)));
        assert!(!writes_own_report("Write", &input(&own), "leaf", None));
    }

    #[test]
    fn legacy_ai_names_a_file_under_the_root_dot_ai() {
        let roots = [std::path::PathBuf::from("/repo")];

        assert!(names_legacy_ai_dir("/repo/.ai/specs/x.md", &roots));
        assert!(names_legacy_ai_dir(".ai/specs/x.md", &roots));
        assert!(names_legacy_ai_dir(".ai\\specs\\x.md", &roots));
        assert!(names_legacy_ai_dir("\\repo\\.ai\\specs\\x.md", &roots));
        assert!(names_legacy_ai_dir("src/../.ai/x", &roots));
    }

    #[test]
    fn legacy_ai_does_not_name_lookalikes_or_other_roots() {
        let roots = [std::path::PathBuf::from("/repo")];

        assert!(!names_legacy_ai_dir(".aix/x", &roots));
        assert!(!names_legacy_ai_dir(".ai-old/x", &roots));
        assert!(!names_legacy_ai_dir("docs/.ai/x", &roots));
        assert!(!names_legacy_ai_dir("/other/.ai/x", &roots));
        assert!(!names_legacy_ai_dir(".ai", &roots));
        assert!(!names_legacy_ai_dir("../.ai/x", &roots));
    }

    #[test]
    fn legacy_ai_deny_names_the_state_dir_from_project_json() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let state = dir.path().join("state-dir");
        std::fs::create_dir_all(root.join(".nucleos/workflow")).unwrap();
        std::fs::write(
            root.join(".nucleos/workflow/project.json"),
            serde_json::json!({"state_dir": state.to_str().unwrap()}).to_string(),
        )
        .unwrap();
        let target = root.join(".ai").join("notes").join("x.md");
        let payload = write_payload("Write", target.to_str().unwrap());

        let Json(decision) =
            legacy_ai_write_decision(&payload, Some(root.as_path())).expect("a deny");

        assert_eq!(decision.decision, "deny", "{}", decision.reason);
        assert!(
            decision.reason.contains("<state_dir>"),
            "got {:?}",
            decision.reason
        );
        assert!(
            decision.reason.contains(state.to_string_lossy().as_ref()),
            "the reason must carry the resolved state dir, got {:?}",
            decision.reason
        );
    }

    #[test]
    fn legacy_ai_write_decision_ignores_reads_and_a_run_that_is_not_in_flight() {
        let root = Path::new("/repo");

        let read = write_payload("Read", "/repo/.ai/x.md");
        assert!(legacy_ai_write_decision(&read, Some(root)).is_none());

        let write = write_payload("Write", "/repo/.ai/x.md");
        assert!(legacy_ai_write_decision(&write, None).is_none());
    }

    #[test]
    fn legacy_ai_resolves_a_relative_path_against_cwd() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("repo");
        let core = root.join("core");
        std::fs::create_dir_all(root.join(".nucleos/workflow")).unwrap();
        std::fs::create_dir_all(&core).unwrap();
        std::fs::write(
            root.join(".nucleos/workflow/project.json"),
            serde_json::json!({"state_dir": dir.path().join("state").to_str().unwrap()})
                .to_string(),
        )
        .unwrap();

        // From the root, a spelling that leaves and re-enters the root still names its `.ai`.
        let reentering = write_payload("Write", "../repo/.ai/specs/x.md");
        let Json(decision) = legacy_ai_write_decision(&reentering, Some(root.as_path()))
            .expect("`../repo/.ai/...` from the root names the root's `.ai`");
        assert_eq!(decision.decision, "deny", "{}", decision.reason);

        // From `<root>/core`, a relative `.ai/x.md` is `core/.ai`, not the root's `.ai`.
        let nested = write_payload("Write", ".ai/x.md");
        assert!(
            legacy_ai_write_decision(&nested, Some(core.as_path())).is_none(),
            "`.ai/x.md` from `<root>/core` is `core/.ai/x.md`"
        );
    }

    #[cfg(windows)]
    #[test]
    fn legacy_ai_names_verbatim_and_trailing_dot_spellings() {
        let roots = [std::path::PathBuf::from(r"C:\repo")];

        assert!(names_legacy_ai_dir(r"\\?\C:\repo\.ai\x.md", &roots));
        // Win32 strips a trailing dot or space from a path segment, so these open `.ai` too.
        assert!(names_legacy_ai_dir(r"C:\repo\.ai.\x.md", &roots));
        assert!(names_legacy_ai_dir(r"C:\repo\.ai \x.md", &roots));
    }
}
