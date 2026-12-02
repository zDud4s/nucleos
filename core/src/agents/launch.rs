//! Deciding how a catalogue agent launches: which engines may run it, whether the caller or the
//! agent pinned one, the prompt, and the shape its answer must have.
//!
//! This module never touches the network. It narrows the candidates and hands them back in
//! [`AgentLaunch::runners`]; whoever launches asks the router with exactly those
//! (`Router::build_request(&query, &launch.runners)`). When the router does not answer, the caller
//! uses [`fallback_engine`], which only lets the default engine launch if it is among `runners`.

use nucleos_base::agent::{Agent, Capability};

use super::capabilities::{self, Engine, EngineTools};
use super::output::OutputShape;
use super::package::{self, PackageRef};
use super::prompt::{self, ProjectContext};
use crate::execution::runner::{Permission, ToolPolicy};
use crate::models::route_advice::{RunShape, RunnerKind};
use crate::state::AppState;

/// What the caller pins: a workflow node's `tool`/`model`. Teams pin nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Pins {
    pub engine: Option<String>,
    pub model: Option<String>,
}

#[derive(Debug)]
pub struct AgentLaunch {
    pub prompt: String,
    /// The engines the router may choose from (a single one when pinned to a CLI; empty when the
    /// pin is the local engine, which no router reaches).
    pub runners: Vec<RunnerKind>,
    /// The pinned engine and its model (`""` when the pin names none).
    pub pin: Option<(Engine, String)>,
    pub output: OutputShape,
    pub tool_policy: ToolPolicy,
    /// What the pinned engine needs; `None` when nothing is pinned (translate for the chosen
    /// engine with `capabilities::translate` once the router has answered).
    pub tools: Option<EngineTools>,
    /// The Claude built-in tools the agent's capabilities grant (`WebSearch`, `WebFetch` for `web`).
    /// Derived from the capabilities even when nothing is pinned, because the router may still land
    /// the launch on Claude and the grant must be there when it does; empty when the pin names
    /// another engine, which has no such tools.
    pub builtin_tools: Vec<String>,
}

#[derive(Debug)]
pub enum LaunchError {
    /// A pin names an engine that cannot honour the agent's capabilities. Carries the agent ref.
    Unsupported(String, capabilities::Unsupported),
    /// No engine is left to run the agent, or a pin names an engine that does not exist.
    NoRunner(String),
    /// The package the catalogue row points at is not installed or is unreadable.
    PackageMissing(String),
    /// The router gave no advice and the default engine is not allowed for this agent.
    Router(String),
}

impl std::fmt::Display for LaunchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(agent, why) => write!(f, "{agent} cannot launch: {why}"),
            Self::NoRunner(why) | Self::PackageMissing(why) | Self::Router(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for LaunchError {}

/// An unpinned launch lands on the daemon's runner, which is agy under `primary_runner: agy`; agents
/// never run on agy, so it is refused by name. A pinned launch is not touched here.
fn refuse_unpinned_on_agy_primary(
    label: &str,
    pinned: bool,
    models: &crate::config::ModelsConfig,
) -> Result<(), LaunchError> {
    if pinned {
        return Ok(());
    }
    crate::engines::refuse_agy_primary(models)
        .map_err(|why| LaunchError::NoRunner(format!("{label}: {why}")))
}

/// `runners = eligible ∩ translatable − braked`, in `eligible`'s order.
pub fn narrow_runners(
    eligible: Vec<RunnerKind>,
    translatable: &[RunnerKind],
    braked: &[RunnerKind],
) -> Vec<RunnerKind> {
    eligible
        .into_iter()
        .filter(|kind| translatable.contains(kind) && !braked.contains(kind))
        .collect()
}

/// What to launch on when the router gave no advice: the default engine, but only if it is one of
/// the agent's `runners`.
pub fn fallback_engine(
    default: RunnerKind,
    runners: &[RunnerKind],
) -> Result<RunnerKind, LaunchError> {
    if runners.contains(&default) {
        Ok(default)
    } else {
        Err(LaunchError::Router(format!(
            "the llm-router gave no advice and the default engine {} is not one this agent may run on",
            default.as_str()
        )))
    }
}

/// The decision, over plain values: no state, no router handle, no I/O.
#[derive(Debug)]
struct Plan {
    runners: Vec<RunnerKind>,
    pin: Option<(Engine, String)>,
    tools: Option<EngineTools>,
}

/// The engine and model a pin names: the caller's first, then the agent row's. A model alone
/// pins nothing (the router picks models), except a `gemini-api/` model id on an agent with no
/// engine: that names the Gemini route, so it yields the `gemini-api` engine and `plan_launch`
/// refuses it by name instead of letting it fall through to the router. An explicit engine wins.
fn effective_pin(pins: &Pins, agent: &Agent) -> Option<(String, String)> {
    if let Some(engine) = pins.engine.as_deref().filter(|e| !e.is_empty()) {
        return Some((engine.to_owned(), pins.model.clone().unwrap_or_default()));
    }
    let model = pins.model.clone().or_else(|| agent.model.clone());
    let Some(engine) = agent.engine.as_deref().filter(|e| !e.is_empty()) else {
        let gemini_prefix = format!("{}/", crate::engines::GEMINI_API);
        return model
            .filter(|id| id.starts_with(&gemini_prefix))
            .map(|id| (crate::engines::GEMINI_API.to_owned(), id));
    };
    Some((engine.to_owned(), model.unwrap_or_default()))
}

fn caps_list(caps: &[Capability]) -> String {
    caps.iter()
        .map(|cap| cap.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

/// `eligible` is `None` when routing is off: nothing narrows beyond translation, and the daemon's
/// own runner launches. `braked` is ignored then.
fn plan_launch(
    label: &str,
    caps: &[Capability],
    pin: Option<(String, String)>,
    eligible: Option<Vec<RunnerKind>>,
    braked: &[RunnerKind],
) -> Result<Plan, LaunchError> {
    if let Some((name, model)) = pin {
        if name == crate::engines::GEMINI_API {
            return Err(LaunchError::NoRunner(format!(
                "{label}: {}",
                crate::engines::GEMINI_API_REFUSAL
            )));
        }
        let engine = match name.as_str() {
            "local" => Engine::Local,
            other => RunnerKind::parse(other).map(Engine::from).ok_or_else(|| {
                LaunchError::NoRunner(format!("{label} is pinned to unknown engine `{other}`"))
            })?,
        };
        if engine == Engine::Agy {
            return Err(LaunchError::NoRunner(format!(
                "{label}: {}",
                crate::engines::AGY_REFUSAL
            )));
        }
        let tools = capabilities::translate(engine, caps)
            .map_err(|why| LaunchError::Unsupported(label.to_owned(), why))?;
        let runners = runners_for_pin(engine, label)?;
        return Ok(Plan {
            runners,
            pin: Some((engine, model)),
            tools: Some(tools),
        });
    }
    let translatable = capabilities::translatable_runners(caps);
    let runners = match eligible {
        Some(eligible) => narrow_runners(eligible, &translatable, braked),
        None => translatable,
    };
    if runners.is_empty() {
        return Err(LaunchError::NoRunner(format!(
            "{label} asks for [{}]; no available engine can run it",
            caps_list(caps)
        )));
    }
    Ok(Plan {
        runners,
        pin: None,
        tools: None,
    })
}

/// The runners a pin on `engine` may use. An engine with no arm is refused by name, never run
/// as Claude.
fn runners_for_pin(engine: Engine, label: &str) -> Result<Vec<RunnerKind>, LaunchError> {
    // A registered engine is its own runner.
    if let Some(kind) =
        RunnerKind::parse(engine.as_str()).filter(|&kind| capabilities::is_registered(kind))
    {
        return Ok(vec![kind]);
    }
    Ok(match engine {
        Engine::Local => Vec::new(),
        // Refused by the caller; no runner is ever listed for agy.
        Engine::Agy => Vec::new(),
        other => {
            return Err(LaunchError::NoRunner(format!(
                "{label}: the {} engine is not available for agents, teams or council",
                other.as_str()
            )));
        }
    })
}

/// The Claude built-ins `caps` grant that a loadout can list, or none when `pin` names another
/// engine.
fn claude_builtins(caps: &[Capability], pin: Option<&(Engine, String)>) -> Vec<String> {
    if pin.is_some_and(|(engine, _)| !capabilities::enforces_denied_tools(*engine)) {
        return Vec::new();
    }
    capabilities::translate(Engine::Claude, caps)
        .map(|tools| tools.claude_allowed_tools)
        .unwrap_or_default()
        .into_iter()
        .filter(|tool| crate::loadout::is_engine_builtin(tool))
        .collect()
}

/// The launch of `agent` for `task`, with no project context (see [`resolve_agent_launch_with`]).
pub async fn resolve_agent_launch(
    state: &AppState,
    agent: &Agent,
    pins: Pins,
    task: &str,
    loadout_block: &str,
    contract: Option<&str>,
    addendum: Option<&str>,
) -> Result<AgentLaunch, LaunchError> {
    resolve_agent_launch_with(
        state,
        agent,
        pins,
        task,
        loadout_block,
        contract,
        &ProjectContext::default(),
        addendum,
    )
    .await
}

/// The launch of `agent`: engine candidates, pin, prompt and output shape.
///
/// A `contract` replaces `output.md` as the shape told to the model; it is never validated here
/// (a workflow packet is validated by the workflow). A user agent has no package: its prompt is
/// `task` followed by `loadout_block`, which is what the team launchers already send, and it has
/// no output shape to validate unless a contract tells the model one.
///
/// An `addendum` is a caller's own text (the exam's principle on trial) appended last, after a blank
/// line, to the prompt that is actually delivered. It is a launch input rather than a field of
/// `agent`, because the launch builds its prompt from the package or from `task`, never from
/// `agent.prompt`.
#[allow(clippy::too_many_arguments)]
pub async fn resolve_agent_launch_with(
    state: &AppState,
    agent: &Agent,
    pins: Pins,
    task: &str,
    loadout_block: &str,
    contract: Option<&str>,
    project: &ProjectContext,
    addendum: Option<&str>,
) -> Result<AgentLaunch, LaunchError> {
    let caps = agent.capability_set();
    let tool_policy = capabilities::tool_policy_of(&caps);
    let label = agent
        .package_ref
        .clone()
        .unwrap_or_else(|| agent.name.clone());

    let router = state.runner.router();
    let eligible = router.as_ref().map(|router| {
        router.eligible(RunShape {
            permission: Permission::Default,
            classifier_governs_tools: false,
            tool_policy,
            resume: false,
            gate_ready: crate::models::route_advice::codex_gate_ready(),
        })
    });
    // Asked only when there is a router and no pin: a pinned launch is not narrowed.
    let pinned = effective_pin(&pins, agent);
    let braked = if eligible.is_some() && pinned.is_none() {
        crate::models::route_advice::braked_runners(&state.pool).await
    } else {
        Vec::new()
    };
    refuse_unpinned_on_agy_primary(
        &label,
        pinned.is_some(),
        &crate::config::models_config_now(),
    )?;
    let plan = plan_launch(&label, &caps, pinned, eligible, &braked)?;

    let (prompt, output) = if agent.is_package() {
        let reference = agent
            .package_ref
            .as_deref()
            .ok_or_else(|| LaunchError::PackageMissing(format!("{label} has no package ref")))
            .and_then(|text| {
                PackageRef::parse(text)
                    .map_err(|error| LaunchError::PackageMissing(format!("{label}: {error}")))
            })?;
        let home = state
            .machine_config_root
            .as_ref()
            .ok_or_else(|| LaunchError::PackageMissing(format!("{label}: no agents directory")))?
            .join("agents");
        let pkg = package::load_installed(&home, &reference)
            .map_err(|error| LaunchError::PackageMissing(format!("{label}: {error}")))?;
        let output = match contract {
            Some(text) => OutputShape::free(text),
            None => super::output::parse_output_md(&pkg.output_md).map_err(|error| {
                LaunchError::PackageMissing(format!("{label}: output.md: {error}"))
            })?,
        };
        let prompt = prompt::build_prompt(&pkg, project, loadout_block, &output.instruction, task);
        (prompt, output)
    } else {
        let output = OutputShape::free(contract.unwrap_or(""));
        let mut prompt = format!("{task}{loadout_block}");
        if let Some(text) = contract {
            prompt = format!("{prompt}\n\n# Required output format\n{text}");
        }
        (prompt, output)
    };

    let prompt = match addendum {
        Some(text) => format!("{prompt}\n\n{text}"),
        None => prompt,
    };
    let builtin_tools = claude_builtins(&caps, plan.pin.as_ref());
    Ok(AgentLaunch {
        prompt,
        runners: plan.runners,
        pin: plan.pin,
        output,
        tool_policy,
        tools: plan.tools,
        builtin_tools,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use Capability::*;
    // Associated consts cannot be imported with `use`; local consts keep the short names.
    #[allow(non_upper_case_globals)]
    const Claude: RunnerKind = RunnerKind::Claude;
    #[allow(non_upper_case_globals)]
    const Codex: RunnerKind = RunnerKind::Codex;

    /// A pin on an engine the launcher does not know is refused by name, never run as Claude.
    /// The pin reaches `plan_launch` as a string, so "zed" is refused at the parse step; the
    /// wildcard arm of `runners_for_pin` is covered by its own test below.
    #[test]
    fn plan_launch_refuses_unwired_engine() {
        let error = plan_launch(
            "r@1.0.0",
            &[FsRead],
            Some(("zed".to_owned(), "any-model".to_owned())),
            None,
            &[],
        )
        .expect_err("an unwired engine is refused");
        assert!(matches!(error, LaunchError::NoRunner(_)), "{error:?}");
        assert!(error.to_string().contains("zed"), "{error}");
        assert!(!error.to_string().contains("Claude"), "{error}");
    }

    #[test]
    fn runners_for_pin_refuses_unwired_engine_by_name() {
        let error = runners_for_pin(Engine::for_test("zed"), "r@1.0.0")
            .expect_err("an unwired engine has no runner list");
        assert!(matches!(error, LaunchError::NoRunner(_)), "{error:?}");
        assert!(
            error
                .to_string()
                .contains("the zed engine is not available for agents, teams or council"),
            "{error}"
        );
    }

    /// The registry read answers as the name arms did: a registered engine is its own runner, the
    /// local model and agy list none.
    #[test]
    fn runners_for_pin_reads_the_registry() {
        let runners = |engine| runners_for_pin(engine, "r@1.0.0").unwrap();
        assert_eq!(runners(Engine::Claude), vec![Claude]);
        assert_eq!(runners(Engine::Codex), vec![Codex]);
        assert!(runners(Engine::Local).is_empty());
        assert!(runners(Engine::Agy).is_empty());
    }

    #[test]
    fn narrowing_is_eligible_and_translatable_minus_braked() {
        assert_eq!(
            narrow_runners(vec![Claude, Codex], &[Claude, Codex], &[]),
            vec![Claude, Codex]
        );
        assert_eq!(
            narrow_runners(vec![Claude, Codex], &[Claude, Codex], &[Claude]),
            vec![Codex]
        );
        assert_eq!(
            narrow_runners(vec![Claude, Codex], &[Claude], &[]),
            vec![Claude]
        );
        assert_eq!(
            narrow_runners(vec![Claude], &[Codex], &[]),
            Vec::<RunnerKind>::new()
        );
        assert!(narrow_runners(vec![Claude, Codex], &[Claude, Codex], &[Claude, Codex]).is_empty());
    }

    #[test]
    fn web_grants_the_claude_builtins_even_unpinned_and_nothing_else_does() {
        let names = |caps: &[Capability], pin: Option<(Engine, String)>| {
            let mut names = claude_builtins(caps, pin.as_ref());
            names.sort();
            names
        };
        assert_eq!(names(&[FsRead, Web], None), vec!["WebFetch", "WebSearch"]);
        assert_eq!(
            names(&[Web], Some((Engine::Claude, String::new()))),
            vec!["WebFetch", "WebSearch"]
        );
        assert!(names(&[FsRead, FsWrite, Shell], None).is_empty());
        assert!(names(&[Web], Some((Engine::Codex, "m".to_owned()))).is_empty());
    }

    #[test]
    fn nothing_left_fails_before_any_request() {
        let error = plan_launch(
            "reviewer@1.0.0",
            &[Shell],
            None,
            Some(vec![Claude]),
            &[Claude],
        )
        .unwrap_err();
        assert!(matches!(error, LaunchError::NoRunner(_)));
        assert_eq!(
            error.to_string(),
            "reviewer@1.0.0 asks for [shell]; no available engine can run it"
        );
        // Nothing eligible at all (e.g. a resume-shaped run) fails the same way.
        assert!(plan_launch("a", &[FsRead], None, Some(Vec::new()), &[]).is_err());
    }

    #[test]
    fn a_pin_on_an_engine_that_cannot_translate_fails() {
        let pin = Some(("local".to_owned(), "qwen".to_owned()));
        let error = plan_launch("coder@1.0.0", &[FsRead, Shell], pin, None, &[]).unwrap_err();
        assert!(matches!(error, LaunchError::Unsupported(ref agent, _) if agent == "coder@1.0.0"));
        assert!(error.to_string().starts_with("coder@1.0.0 cannot launch"));
    }

    #[test]
    fn a_pin_is_kept_and_not_narrowed_by_the_router_facts() {
        let pin = Some(("codex".to_owned(), "gpt-x".to_owned()));
        let plan = plan_launch("a", &[FsRead], pin, Some(vec![Claude]), &[Codex]).unwrap();
        assert_eq!(plan.runners, vec![Codex]);
        assert_eq!(plan.pin, Some((Engine::Codex, "gpt-x".to_owned())));
        assert!(plan.tools.is_some());
        let local = plan_launch(
            "a",
            &[McpNucleos],
            Some(("local".into(), "m".into())),
            None,
            &[],
        )
        .unwrap();
        assert!(local.runners.is_empty());
        assert_eq!(local.pin, Some((Engine::Local, "m".to_owned())));
        assert!(matches!(
            plan_launch("a", &[], Some(("gemini".into(), String::new())), None, &[]),
            Err(LaunchError::NoRunner(_))
        ));
    }

    #[test]
    fn agent_launch_refuses_agy_by_name() {
        // Pinned by the caller or by the agent row: the pin is where an engine name enters.
        let pin = Some(("agy".to_owned(), "agy/gemini-3.8-flash-high".to_owned()));
        let error = plan_launch("coder@1.0.0", &[McpNucleos], pin, None, &[]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("the agy engine is not available for agents, teams or council"),
            "{error}"
        );
        // Not pinned: agy is never one of the runners a launch may narrow to, gate or no gate.
        let plan = plan_launch("a", &[McpNucleos], None, None, &[]).unwrap();
        assert!(!plan.runners.contains(&RunnerKind::Agy));
    }

    /// E24: gemini-api is an agent engine name but no launch can run it; the pin is refused by
    /// name, with the engine's own refusal text rather than "unknown engine".
    #[test]
    fn agent_launch_refuses_gemini_api_by_name() {
        let pin = Some(("gemini-api".to_owned(), "gemini-3.8-flash".to_owned()));
        let error = plan_launch("coder@1.0.0", &[McpNucleos], pin, None, &[]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(crate::engines::GEMINI_API_REFUSAL),
            "{error}"
        );
    }

    /// E25: a `gemini-api/` model id on an agent that names no engine is still a Gemini pick, so
    /// it is refused by name instead of falling through to the router. Composes the two pure steps
    /// `resolve_agent_launch_with` runs: the pin the agent and caller yield, then the plan.
    #[test]
    fn a_gemini_model_id_with_no_engine_is_refused_by_name() {
        let agent = Agent {
            id: "i".into(),
            name: "n".into(),
            speciality: "s".into(),
            prompt: "p".into(),
            engine: None,
            model: Some("gemini-api/x".into()),
            capabilities: Vec::new(),
            source: "user".into(),
            package_ref: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let pin = effective_pin(&Pins::default(), &agent);
        let error = plan_launch("coder@1.0.0", &[McpNucleos], pin, None, &[]).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(crate::engines::GEMINI_API_REFUSAL),
            "{error}"
        );
    }

    /// E16 F3: an unpinned launch under `primary_runner: agy` would land on the daemon's runner.
    #[test]
    fn unpinned_agent_refuses_an_agy_primary() {
        let primary = |name: &str| crate::config::ModelsConfig {
            primary_runner: Some(name.to_owned()),
            ..crate::config::ModelsConfig::default()
        };
        let error =
            refuse_unpinned_on_agy_primary("coder@1.0.0", false, &primary("agy")).unwrap_err();
        assert!(matches!(error, LaunchError::NoRunner(_)), "{error:?}");
        assert_eq!(
            error.to_string(),
            "coder@1.0.0: the agy engine is not available for agents, teams or council"
        );
        // A pin to another engine under an agy primary still launches.
        assert!(refuse_unpinned_on_agy_primary("coder@1.0.0", true, &primary("agy")).is_ok());
        assert!(refuse_unpinned_on_agy_primary("coder@1.0.0", false, &primary("claude")).is_ok());
        assert!(
            refuse_unpinned_on_agy_primary(
                "coder@1.0.0",
                false,
                &crate::config::ModelsConfig::default()
            )
            .is_ok()
        );
    }

    #[test]
    fn without_a_router_only_translation_narrows() {
        let plan = plan_launch("a", &[FsRead], None, None, &[Claude]).unwrap();
        assert_eq!(plan.runners, vec![Claude, Codex]);
        assert!(plan.pin.is_none());
    }

    #[test]
    fn a_router_that_is_down_launches_the_default_only_if_it_is_allowed() {
        assert_eq!(fallback_engine(Claude, &[Claude, Codex]).unwrap(), Claude);
        assert!(matches!(
            fallback_engine(Claude, &[Codex]),
            Err(LaunchError::Router(_))
        ));
    }

    #[test]
    fn the_caller_pin_wins_over_the_agent_row_and_a_model_alone_pins_nothing() {
        let agent = |engine: Option<&str>, model: Option<&str>| Agent {
            id: "i".into(),
            name: "n".into(),
            speciality: "s".into(),
            prompt: "p".into(),
            engine: engine.map(str::to_owned),
            model: model.map(str::to_owned),
            capabilities: Vec::new(),
            source: "user".into(),
            package_ref: None,
            created_at: String::new(),
            updated_at: String::new(),
        };
        let pins = |engine: Option<&str>, model: Option<&str>| Pins {
            engine: engine.map(str::to_owned),
            model: model.map(str::to_owned),
        };
        assert_eq!(
            effective_pin(
                &pins(Some("codex"), Some("m1")),
                &agent(Some("claude"), Some("m2"))
            ),
            Some(("codex".into(), "m1".into()))
        );
        assert_eq!(
            effective_pin(&pins(None, None), &agent(Some("claude"), Some("m2"))),
            Some(("claude".into(), "m2".into()))
        );
        assert_eq!(
            effective_pin(&pins(None, Some("m")), &agent(None, Some("m2"))),
            None
        );
    }

    fn user_agent() -> Agent {
        Agent {
            id: "u".into(),
            name: "u".into(),
            speciality: "s".into(),
            // never read by the launch: the guard of this module's addendum
            prompt: "AGENT-ROW-PROMPT".into(),
            engine: None,
            model: None,
            capabilities: Vec::new(),
            source: "user".into(),
            package_ref: None,
            created_at: String::new(),
            updated_at: String::new(),
        }
    }

    // Guards: a caller's text added to `agent.prompt` is lost, because the launch never reads it.
    #[tokio::test]
    async fn the_addendum_reaches_a_non_package_agents_prompt_last() {
        crate::project::rules::testing::hold_shared();
        let state = crate::channels::testkit::state().await;
        let launch = |addendum: Option<&'static str>| {
            let state = &state;
            async move {
                resolve_agent_launch(
                    state,
                    &user_agent(),
                    Pins::default(),
                    "the task",
                    "",
                    None,
                    addendum,
                )
                .await
                .unwrap()
            }
        };
        let with = launch(Some("Principle: be exact.")).await;
        let without = launch(None).await;
        assert_eq!(
            with.prompt,
            format!("{}\n\nPrinciple: be exact.", without.prompt)
        );
        assert!(!with.prompt.contains("AGENT-ROW-PROMPT"));
        assert!(!without.prompt.contains("Principle:"));
        assert_eq!(with.tool_policy, without.tool_policy);
        assert_eq!(with.runners, without.runners);
    }
}
