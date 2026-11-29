//! The router-facing half of a node launch: what a launcher asked of the llm-router.

/// The engine-side half of a node launch, as `create_run_with` copies it into the router query:
/// a restriction of the runners the router may choose from, a pin that bypasses it, and whether the
/// run's answer will be validated later (which keeps the router's outcome report for after that).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct NodeLaunchRoute {
    pub restrict_runners: Option<Vec<crate::models::route_advice::RunnerKind>>,
    pub pin: Option<crate::models::route_advice::EnginePinRoute>,
    pub judged_later: bool,
    /// The node's own effort when it is not pinned; see `RouteQuery::effort`.
    pub effort: Option<String>,
    /// The agent's Codex settings, for a router that moves the unpinned node to Codex.
    pub codex_profile: Option<crate::models::route_advice::CodexProfile>,
}

impl NodeLaunchRoute {
    /// The route a resolved engine choice implies. A pin carries the runner both as `pin` (the router
    /// is bypassed) and as the only runner allowed, so nothing widens it; `Auto` leaves the router
    /// free and is the default route.
    pub fn from_choice(choice: crate::engines::choice::EngineChoice) -> Self {
        match choice {
            crate::engines::choice::EngineChoice::Auto => Self::default(),
            crate::engines::choice::EngineChoice::Pin(pin) => Self {
                restrict_runners: Some(vec![pin.runner]),
                pin: Some(crate::models::route_advice::EnginePinRoute {
                    runner: pin.runner,
                    model: pin.model,
                    effort: pin.effort,
                    sandbox: None,
                    web_search: None,
                }),
                ..Self::default()
            },
        }
    }
}
