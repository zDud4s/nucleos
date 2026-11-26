//! §spec workflow-auto-afinacao §5.1-5.4
//!
//! The generic gates of the workflow tuner: deterministic checks at the point of application, never
//! instructions in a prompt. A change the tuner wants to make is described as a [`Change`] and
//! passed through [`evaluate`], which answers one [`Verdict`]:
//!
//! 1. classification by allow-list (`gates/tier.rs`): a manifest-declared parameter is tier 1, a
//!    project-local path or overlay target is tier 2, anything shared or structural is tier 3 or
//!    rejected; tier 3 is never applied on its own and comes back as a proposal;
//! 2. the untouchable invariants (`gates.rs`): memory, decisions, plans and specs, the project
//!    boundary, gates and project code;
//! 3. provenance: evidence that used any untrusted-content tool makes the change proposal-only;
//! 4. the privilege ceiling: a piece may hold no tool the project's bundle agents do not already
//!    hold; a new capability is routed to the `loadout_tools` request flow;
//! 5. the mode: a parameter fixed by the owner is never changed, only suggested with numbers.
//!
//! The module knows the contract, never the meaning: no key of any bundle is named here.

mod gates;
pub mod materialize;
pub mod proposals;

pub use gates::{
    Ceiling, Classified, Evidence, PieceKind, SharedScope, Target, Tier, classify, route_capability,
};

use serde_json::Value;

use crate::workflows::param_store::Mode;

/// One change the tuner wants to apply.
#[derive(Debug, Clone, PartialEq)]
pub struct Change {
    pub target: Target,
    /// The tool uses behind the motivation of the change.
    pub evidence: Evidence,
    /// The tools or permissions the new or edited piece would hold; empty for a parameter.
    pub grants: Vec<String>,
    /// The mode of the parameter; ignored for any other target.
    pub mode: Mode,
    /// The value a parameter holds now, for a suggestion's numbers.
    pub current: Option<Value>,
    /// The value the change would write, for a suggestion's numbers.
    pub proposed: Option<Value>,
}

/// Why a change was turned into a proposal for the owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProposalReason {
    /// Tier 3: shared or structural.
    Tier3,
    /// The evidence used an untrusted-content tool.
    Untrusted(Vec<String>),
}

/// The answer of the gates.
#[derive(Debug, Clone, PartialEq)]
pub enum Verdict {
    /// Safe to apply autonomously, at this tier.
    Apply(Tier),
    /// Never applied on its own: the owner approves a prepared proposal.
    Proposal(ProposalReason),
    /// The tool set exceeds the ceiling: ask through the `loadout_tools` request flow.
    CapabilityRequest(Vec<String>),
    /// The parameter is fixed by the owner: a suggestion with numbers, nothing is written.
    Suggestion {
        current: Option<Value>,
        proposed: Option<Value>,
    },
    /// Never allowed, whoever asks.
    Rejected(String),
}

/// Run every gate, in order, over one change. `ceiling` is the union of the tools of the project's
/// existing bundle agents.
pub fn evaluate(change: &Change, ceiling: &Ceiling) -> Verdict {
    let tier = match classify(&change.target) {
        Classified::Rejected(why) => return Verdict::Rejected(why),
        Classified::Tier(tier) => tier,
    };
    if let Some(why) = gates::invariant_violation(&change.target) {
        return Verdict::Rejected(why);
    }
    if tier == Tier::Three {
        return Verdict::Proposal(ProposalReason::Tier3);
    }
    let untrusted = change.evidence.untrusted_uses();
    if !untrusted.is_empty() {
        return Verdict::Proposal(ProposalReason::Untrusted(untrusted));
    }
    let excess = ceiling.excess(&change.grants);
    if !excess.is_empty() {
        return Verdict::CapabilityRequest(excess);
    }
    if matches!(change.target, Target::Param(_)) && change.mode == Mode::Fixed {
        return Verdict::Suggestion {
            current: change.current.clone(),
            proposed: change.proposed.clone(),
        };
    }
    Verdict::Apply(tier)
}
