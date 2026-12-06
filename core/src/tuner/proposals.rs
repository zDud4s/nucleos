//! §spec workflow-auto-afinacao §5.1 (tier 3), phase 5
//!
//! A tier 3 change is never applied on its own: the tuner prepares a [`Proposal`] with the
//! measurements behind it and the owner approves. This module only prepares and renders; it has no
//! way to write the change, by construction.

use super::{Ceiling, Change, ProposalReason, SharedScope, Target, Verdict, evaluate};

/// The four metrics that judge a change (spec §6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metric {
    TimePerTask,
    TokensPerTask,
    MemoryWithinBudget,
    OwnerInterventions,
}

impl Metric {
    pub fn label(self) -> &'static str {
        match self {
            Metric::TimePerTask => "time per task",
            Metric::TokensPerTask => "tokens per task",
            Metric::MemoryWithinBudget => "memory within budget",
            Metric::OwnerInterventions => "owner interventions per task",
        }
    }
}

/// One measurement behind a proposal.
#[derive(Debug, Clone, PartialEq)]
pub struct Measurement {
    pub metric: Metric,
    /// The window before; `None` when not measured.
    pub baseline: Option<f64>,
    /// What the change is expected to give, or was seen to give in a trial; `None` when unknown.
    pub expected: Option<f64>,
    /// Comparable tasks behind the numbers.
    pub samples: u32,
}

/// Why a proposal could not be prepared.
#[derive(Debug, Clone, PartialEq)]
pub enum NotPrepared {
    /// The gates gave another verdict: this change is not a proposal.
    OtherVerdict(Verdict),
    /// A proposal without a single measurement is only an opinion.
    NoMeasurements,
}

/// A change waiting for the owner. There is no `apply`.
#[derive(Debug, Clone, PartialEq)]
pub struct Proposal {
    pub what: String,
    pub why: String,
    pub reason: ProposalReason,
    pub measurements: Vec<Measurement>,
}

/// Prepare a proposal from a change the gates turned into one.
pub fn prepare(
    change: &Change,
    ceiling: &Ceiling,
    why: &str,
    measurements: Vec<Measurement>,
) -> Result<Proposal, NotPrepared> {
    let reason = match evaluate(change, ceiling) {
        Verdict::Proposal(reason) => reason,
        other => return Err(NotPrepared::OtherVerdict(other)),
    };
    if measurements.is_empty() {
        return Err(NotPrepared::NoMeasurements);
    }
    Ok(Proposal {
        what: describe(&change.target),
        why: why.trim().to_owned(),
        reason,
        measurements,
    })
}

fn describe(target: &Target) -> String {
    match target {
        Target::Param(decl) => format!("parameter `{}` (reserved for the owner)", decl.name),
        Target::LocalPiece { path, .. } => format!("piece `{path}`"),
        Target::Overlay { path } => format!("overlay `{path}`"),
        Target::ProjectCode { path } => format!("project code `{path}`"),
        Target::NewCapability(tool) => format!("new capability `{tool}`"),
        Target::Shared(scope) => match scope {
            SharedScope::BundleLibrary(name) => format!("bundle library `{name}`"),
            SharedScope::MachineScope(name) => format!("machine scope `{name}`"),
            SharedScope::OtherProject(name) => format!("project `{name}`"),
            SharedScope::PhaseStructure => "phase structure".into(),
            SharedScope::Routing => "routing".into(),
            SharedScope::DispatchTable => "dispatch table".into(),
        },
    }
}

fn number(value: Option<f64>) -> String {
    value.map_or_else(|| "not measured".into(), |v| format!("{v}"))
}

impl Proposal {
    /// The text the owner reads to decide.
    pub fn render(&self) -> String {
        let reason = match &self.reason {
            ProposalReason::Tier3 => "shared or structural: never applied on its own".to_owned(),
            ProposalReason::Untrusted(uses) => {
                format!("motivated by untrusted content ({})", uses.join(", "))
            }
        };
        let mut out = format!(
            "Proposal: {}\nWhy: {}\nWaits for the owner because: {reason}\nMeasurements:\n",
            self.what, self.why
        );
        for m in &self.measurements {
            out.push_str(&format!(
                "- {}: baseline {}, expected {} ({} tasks)\n",
                m.metric.label(),
                number(m.baseline),
                number(m.expected),
                m.samples
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests;
