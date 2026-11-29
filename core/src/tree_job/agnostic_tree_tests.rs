//! The engine-agnostic matrix, tree half (plan item C6.1): what the daemon does with a node run does
//! not depend on which engine ran it. Three configurations (Codex only, Claude only, mixed), no live
//! model.
//!
//! Where each case of the plan item lives:
//! - `the_tree_completes_on_each_engine_config` drives the real-repository tree fixture of
//!   `nesting_e2e.rs` (its `Tree` is `pub(super)` for this).
//! - `the_same_requests_get_the_same_denials_on_both_engines` and the table-level matrix:
//!   `execution/runs/api/agnostic_matrix_tests.rs` and the `node_gate` tests in `hooks/gate.rs`.
//! - A pin to an engine that is not installed or cannot honour the run's shape: the refusal itself is
//!   `models::route_advice` (`a_codex_pinned_job_node_fails_with_a_reason_when_the_gate_is_not_ready`,
//!   `a_pin_to_an_engine_that_is_not_installed_is_refused_without_a_router`) and its reading by the
//!   owner is `node_run::a_pin_to_an_ineligible_engine_fails_the_node_with_the_reason`; the case here
//!   is that every configuration's pinned roles meet that same predicate.
//! - The rest is below.

use std::path::{Path, PathBuf};

use serde_json::json;

use crate::conductor::context::{Fill, allowed_for_node, verdict_for_run};
use crate::config::{ModelPrice, ModelsConfig, stored_cost};
use crate::engines::choice::{EngineSpec, RoleMap, resolve_choice};
use crate::execution::runner::{Permission, RunUsage, ToolPolicy};
use crate::models::route_advice::{RunShape, RunnerKind, codex_refusal};
use crate::tree_cost::ledger::tree_cost;

const ROLES: [&str; 3] = ["root", "orchestrator", "leaf"];
const STARTED: &str = "2026-11-28T09:00:00+00:00";
const NOW: &str = "2026-11-28T10:00:00+00:00";

fn short(text: &str) -> Option<EngineSpec> {
    Some(EngineSpec::Short(text.to_owned()))
}

/// A configuration: its name, the role map and the runner each of root / orchestrator / leaf gets.
fn configs() -> [(&'static str, RoleMap, [RunnerKind; 3]); 3] {
    [
        (
            "codex-only",
            RoleMap {
                all: short("codex"),
                ..RoleMap::default()
            },
            [RunnerKind::Codex; 3],
        ),
        (
            "claude-only",
            RoleMap {
                all: short("claude"),
                ..RoleMap::default()
            },
            [RunnerKind::Claude; 3],
        ),
        (
            "mixed",
            RoleMap {
                root: short("claude"),
                orchestrator: short("codex"),
                leaf: short("codex"),
                ..RoleMap::default()
            },
            [RunnerKind::Claude, RunnerKind::Codex, RunnerKind::Codex],
        ),
    ]
}

/// The runner a role's choice pins, through the same call `tree_job::node_run::launch_route` makes.
fn pinned(map: &RoleMap, role: &str) -> RunnerKind {
    use crate::execution::runs::NodeLaunchRoute;
    let choice = resolve_choice(None, map, role).unwrap();
    NodeLaunchRoute::from_choice(choice)
        .pin
        .map(|pin| pin.runner)
        .unwrap_or_else(|| panic!("{role} is not pinned"))
}

async fn seed_node_run(
    pool: &sqlx::SqlitePool,
    node: &str,
    root: &str,
    kind: &str,
    runner: RunnerKind,
    fill: i64,
) -> i64 {
    let run_id = sqlx::query(
        "INSERT INTO runs (prompt, status, runner, context_fill, created_at, completed_at)
         VALUES ('p', 'running', ?, ?, ?, ?)",
    )
    .bind(runner.as_str())
    .bind(fill)
    .bind(STARTED)
    .bind(NOW)
    .execute(pool)
    .await
    .unwrap()
    .last_insert_rowid();
    sqlx::query(
        "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id, created_at, updated_at)
         VALUES (?, ?, 1, ?, 't', 'g', 'running', ?, ?, ?)",
    )
    .bind(node)
    .bind(root)
    .bind(kind)
    .bind(run_id.to_string())
    .bind(STARTED)
    .bind(NOW)
    .execute(pool)
    .await
    .unwrap();
    run_id
}

/// The forced split reads the node's kind and `runs.context_fill`, never the engine: a Codex run (whose
/// fill the rollout mirror writes) and a Claude run (whose fill the stream writes) reach the wrap limit
/// at the same number and are left the same wind-down tools. The hook side, over a real database, is
/// `hooks::pretool::node_context::tests`.
#[tokio::test]
async fn context_ceiling_wrap_fires_on_both() {
    let handoff = Path::new("/state/nodes/r/n.md");
    let pool = crate::testdb::fresh_pool().await;
    for (config, map, _) in configs() {
        for role in ROLES {
            let runner = pinned(&map, role);
            // Over the wrap limit of the kind (leaf 120k, orchestrator and root 150k), under the block.
            let fill = if role == "leaf" { 125_000 } else { 155_000 };
            let node = format!("{config}-{role}");
            let run_id =
                seed_node_run(&pool, &node, &format!("root-{config}"), role, runner, fill).await;

            let verdict = verdict_for_run(&pool, run_id, None, None)
                .await
                .unwrap()
                .unwrap_or_else(|| panic!("{config} / {role}: the run has a node"));
            assert_eq!(
                verdict.fill,
                Fill::Wrap,
                "{config} / {role} on {}",
                runner.as_str()
            );

            let edit = json!({"file_path": "/work/src/lib.rs"});
            assert!(
                !allowed_for_node("Edit", &edit, role, Some(handoff)),
                "{config} / {role}"
            );
            assert!(
                !allowed_for_node("Bash", &json!({}), role, Some(handoff)),
                "{config} / {role}"
            );
            let close = json!({"outcome": "handoff"});
            assert!(
                allowed_for_node("mcp__nucleos__node_close", &close, role, Some(handoff)),
                "{config} / {role}"
            );
            let own = json!({"file_path": handoff.to_string_lossy()});
            assert!(
                allowed_for_node("Write", &own, role, Some(handoff)),
                "{config} / {role}"
            );
            // Opening a child is an orchestrator's wind-down, never a leaf's.
            assert_eq!(
                allowed_for_node("mcp__nucleos__node_open", &json!({}), role, Some(handoff)),
                role != "leaf",
                "{config} / {role}"
            );
        }
    }
}

/// Every pinned Codex role of every configuration meets the one Codex predicate: a classifier-governed
/// run is refused with its reason while the gate is not ready, and taken once it is. A Claude role is
/// not held to it. (Nothing is substituted: the refusal path never picks another engine, see
/// `route_advice`.)
#[test]
fn a_pin_to_an_unready_engine_is_refused_with_its_reason() {
    let governed = |gate_ready| RunShape {
        permission: Permission::Default,
        classifier_governs_tools: true,
        tool_policy: ToolPolicy::Unrestricted,
        resume: false,
        gate_ready,
    };
    for (config, map, _) in configs() {
        for role in ROLES {
            if pinned(&map, role) != RunnerKind::Codex {
                continue;
            }
            let why = codex_refusal(governed(false))
                .unwrap_or_else(|| panic!("{config} / {role}: an unready gate must refuse"));
            assert!(
                why.contains("Codex") && why.contains("gate is not ready"),
                "{config} / {role}: {why}"
            );
            assert_eq!(codex_refusal(governed(true)), None, "{config} / {role}");
        }
    }
}

/// A run of each engine, priced the way the daemon stores it: Claude keeps the cost its CLI reported,
/// Codex reports none and the price table fills it. The tree ledger then totals the same either way.
#[tokio::test]
async fn cost_is_reported_in_all_three_configs() {
    let mut models = ModelsConfig::default();
    models.model_prices.insert(
        "gpt-test".to_owned(),
        ModelPrice {
            input: Some(2.0),
            output: Some(10.0),
            cache_read: Some(0.5),
            ..ModelPrice::default()
        },
    );
    // 1M input and 100k output: $3.00 from the table above.
    let usage = RunUsage {
        input_tokens: Some(1_000_000),
        output_tokens: Some(100_000),
        cache_read_tokens: Some(0),
        ..RunUsage::default()
    };
    let cost_of = |runner: RunnerKind| match runner {
        RunnerKind::Codex => stored_cost(&models, Some("gpt-test"), true, &usage, None),
        _ => stored_cost(&models, Some("claude-test"), false, &usage, Some(1.25)),
    };
    let pool = crate::testdb::fresh_pool().await;
    for (config, map, pins) in configs() {
        let root = format!("cost-{config}");
        let mut expected = 0.0;
        for (index, role) in ROLES.into_iter().enumerate() {
            let runner = pinned(&map, role);
            assert_eq!(runner, pins[index], "{config} / {role}");
            let cost = cost_of(runner).unwrap_or_else(|| panic!("{config} / {role}: no cost"));
            expected += cost;
            let run_id = sqlx::query(
                "INSERT INTO runs (prompt, status, runner, cost_usd, input_tokens, output_tokens,
                                   created_at, completed_at)
                 VALUES ('p', 'completed', ?, ?, 1000000, 100000, ?, ?)",
            )
            .bind(runner.as_str())
            .bind(cost)
            .bind(STARTED)
            .bind(NOW)
            .execute(&pool)
            .await
            .unwrap()
            .last_insert_rowid();
            sqlx::query(
                "INSERT INTO work_nodes (id, root_id, depth, kind, title, goal, status, run_id,
                                         created_at, updated_at)
                 VALUES (?, ?, 1, ?, 't', 'g', 'done', ?, ?, ?)",
            )
            .bind(format!("{root}-{role}"))
            .bind(&root)
            .bind(role)
            .bind(run_id.to_string())
            .bind(STARTED)
            .bind(NOW)
            .execute(&pool)
            .await
            .unwrap();
        }
        let now = chrono::DateTime::parse_from_rfc3339(NOW)
            .unwrap()
            .with_timezone(&chrono::Utc);
        let total = tree_cost(&pool, &root, now).await.unwrap();
        assert_eq!(total.runs, 3, "{config}");
        // Every run, Codex included, has a figure: nothing is left to the time estimate.
        assert_eq!(total.unmeasured_runs, 0, "{config}");
        assert!(
            (total.measured_usd - expected).abs() < 1e-9,
            "{config}: {total:?}"
        );
        assert!(
            (total.total_usd - expected).abs() < 1e-9,
            "{config}: {total:?}"
        );
        assert!(total.total_usd > 0.0, "{config}");
    }
}

/// Files whose text may tell a run to spawn an engine's CLI: the pipeline fan-out, a known pipeline
/// feature outside this plan (its Codex branch fans a DAG layer out through `codex exec`). Each entry is
/// a path under `core/assets/nucleos-dev`, with `/` separators. Anything else naming such a command is a
/// run launching an engine through another.
const FAN_OUT_ALLOW_LIST: [&str; 5] = [
    ".claude/skills/run-pipeline/SKILL.md",
    "scripts/pipeline_fanout.py",
    "scripts/agent_prefix.py",
    "scripts/test_pipeline_fanout.py",
    "scripts/test_agent_prefix.py",
];

/// The phrases that launch one engine's CLI from another's session.
const SPAWN_PHRASES: [&str; 5] = [
    "claude -p",
    "claude --print",
    "codex exec",
    "\"codex\", \"exec\"",
    "\"claude\", \"-p\"",
];

fn text_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == "__pycache__") {
                continue;
            }
            text_files(&path, out);
        } else if path.extension().is_some_and(|ext| {
            matches!(
                ext.to_str(),
                Some("md" | "py" | "yaml" | "yml" | "sh" | "json" | "toml")
            )
        }) {
            out.push(path);
        }
    }
}

/// No bundle document or script, and no core code outside the engine adapters, tells a run to spawn
/// another engine's CLI. The adapters' own spawn (`engines/adapters/`) is the only place an engine is
/// launched, and only by its own runner.
#[test]
fn nothing_launches_an_engine_through_another() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));

    // 1. The bundle the daemon installs into a project: docs, skills, workflow files, scripts.
    let bundle = manifest.join("assets/nucleos-dev");
    let mut files = Vec::new();
    text_files(&bundle, &mut files);
    assert!(
        files.len() > 10,
        "the bundle was not found at {}",
        bundle.display()
    );
    let mut offenders = Vec::new();
    for file in &files {
        let relative = file
            .strip_prefix(&bundle)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if FAN_OUT_ALLOW_LIST.contains(&relative.as_str()) {
            continue;
        }
        let text = std::fs::read_to_string(file).unwrap_or_default();
        for phrase in SPAWN_PHRASES {
            if text.contains(phrase) {
                offenders.push(format!("{relative}: {phrase}"));
            }
        }
    }
    assert!(
        offenders.is_empty(),
        "a bundle file tells a run to spawn an engine: {offenders:#?}"
    );

    // 2. Core code: no engine CLI is spawned by name outside the adapters (a test module of a file is
    //    exempt, and so are the `*_tests.rs` files).
    let mut sources = Vec::new();
    rust_files(&manifest.join("src"), &mut sources);
    let mut spawners = Vec::new();
    for file in sources {
        let relative = file
            .strip_prefix(manifest)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if relative.starts_with("src/engines/adapters/") || relative.ends_with("_tests.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        // Only the part before the file's test module counts.
        let code = text.split("#[cfg(test)]").next().unwrap_or_default();
        for name in ["claude", "codex"] {
            if code.contains(&format!("Command::new(\"{name}\")")) {
                spawners.push(format!("{relative}: Command::new(\"{name}\")"));
            }
        }
    }
    assert!(
        spawners.is_empty(),
        "an engine is spawned outside its adapter: {spawners:#?}"
    );
}

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

/// The same scripted tree (root -> orchestrator -> leaf, plus a sibling leaf) under each engine
/// configuration, over the real-repository fixture of `nesting_e2e`. The engine map is stored in the
/// manifest the way a tree launch's `engine` is; what it changes is only the router half of a node's
/// launch, so the tree must reach the same end state on every config. The agents are played by the test.
/// One test per config: each `Tree` fixture holds the process-wide env lock, so two in one test
/// would violate the lock order.
#[tokio::test]
async fn the_tree_completes_on_each_engine_config() {
    the_tree_completes_on_config(0).await;
}

#[tokio::test]
async fn the_tree_completes_on_the_claude_only_config() {
    the_tree_completes_on_config(1).await;
}

#[tokio::test]
async fn the_tree_completes_on_the_mixed_config() {
    the_tree_completes_on_config(2).await;
}

async fn the_tree_completes_on_config(nth: usize) {
    use super::model::JOB_TERMINAL_STATE;
    use super::nesting_e2e::{Tree, green_gate};

    let jobs = ["e2e-engine-codex", "e2e-engine-claude", "e2e-engine-mixed"];
    for (job_id, (config, map, pins)) in jobs.into_iter().zip(configs()).skip(nth).take(1) {
        let tree = Tree::new(job_id, 6).await;
        let mut stored = tree.fx.job(job_id).await;
        stored.manifest.extra.insert(
            super::http::ENGINE_KEY.to_owned(),
            serde_json::to_value(&map).unwrap(),
        );
        super::store::update(&tree.fx.state.pool, &stored)
            .await
            .unwrap();

        // The stored map resolves each role to its pin, the way `tree_launch_context` reads it back.
        let from_manifest: RoleMap = serde_json::from_value(
            tree.fx.job(job_id).await.manifest.extra[super::http::ENGINE_KEY].clone(),
        )
        .unwrap();
        for (role, expected) in ROLES.into_iter().zip(pins) {
            let route =
                super::node_run::launch_route(Some(&from_manifest), &RoleMap::default(), role)
                    .unwrap();
            assert_eq!(
                route.pin.map(|pin| pin.runner),
                Some(expected),
                "{config} / {role}"
            );
        }

        let b = tree
            .started(
                &tree.root,
                "b",
                &["b/**"],
                Some("orchestrator"),
                Some(300_000),
            )
            .await;
        let b_node = b["node_id"].as_str().unwrap().to_owned();
        let c = tree
            .started(&b_node, "b-c", &["b/c/**"], Some("leaf"), Some(50_000))
            .await;
        let d = tree
            .started(&tree.root, "d", &["d/**"], Some("leaf"), Some(50_000))
            .await;
        for started in [&b, &c, &d] {
            assert!(
                started["run_id"].as_i64().is_some(),
                "{config}: {started:?}"
            );
        }
        tree.leaf_works(&c, "b/c/x.txt").await;
        tree.leaf_works(&d, "d/x.txt").await;
        tree.reports(&b, "done").await;
        tree.fx.root_done(job_id).await;
        let gate = green_gate();

        tree.drive(&gate).await;

        for file in ["b/c/x.txt", "d/x.txt"] {
            assert!(tree.feature_has(file), "{config}: {file}");
        }
        let questions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM decisions")
            .fetch_one(&tree.fx.state.pool)
            .await
            .unwrap();
        assert_eq!(questions, 0, "{config}: nobody was parked");
        assert_eq!(tree.status().await["state"], JOB_TERMINAL_STATE, "{config}");
    }
}
