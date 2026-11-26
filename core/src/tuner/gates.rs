//! §spec workflow-auto-afinacao §5.2
//!
//! The scope limits of the tuner, enforced in code at the point of application: the untouchable
//! invariants, the provenance rule and the privilege ceiling. Tier classification lives in
//! `gates/tier.rs`. Nothing here names a key or a tool of any bundle's workflow.

mod tier;

#[cfg(test)]
mod tests;

use std::collections::BTreeSet;

use crate::loadout::CLAUDE_WEB_BUILTINS;
use crate::tool_loadout::{self, RequestError, Requested};

pub use tier::{Classified, PieceKind, SharedScope, Target, Tier, classify};

/// Path segments (extension ignored) of content the owner keeps out of git, and the tuner out of
/// reach of: memory, decisions, plans and specs.
const OWNER_CONTENT: [&str; 4] = ["memory", "decisions", "plans", "specs"];

/// Path segments (extension ignored) of the gates and of git's own files.
const GATE_FILES: [&str; 5] = ["gates", ".git", ".github", ".githooks", "check_invariants"];

/// A tool whose name contains one of these reads content a stranger may have written. An
/// over-approximation, accepted by the spec: no taint tracking.
const UNTRUSTED_HINTS: [&str; 6] = ["web", "mail", "download", "browser", "fetch", "http"];

/// The marker the daemon wraps untrusted tool output in.
const UNTRUSTED_MARKER: &str = "<<<untrusted:";

/// The tool uses (and, when known, the output) behind the motivation of a change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Evidence {
    pub tool_uses: Vec<String>,
    /// Some of the evidence came wrapped in the untrusted-content marker.
    pub wrapped_untrusted: bool,
}

impl Evidence {
    pub fn from_tools<S: AsRef<str>>(tools: &[S]) -> Self {
        Self {
            tool_uses: tools.iter().map(|tool| tool.as_ref().to_owned()).collect(),
            wrapped_untrusted: false,
        }
    }

    /// The same evidence, also flagged when `output` carries the untrusted marker.
    pub fn with_output(mut self, output: &str) -> Self {
        self.wrapped_untrusted |= output.contains(UNTRUSTED_MARKER);
        self
    }

    /// The tool uses that make the change proposal-only; the marker counts as one.
    pub fn untrusted_uses(&self) -> Vec<String> {
        let mut uses: Vec<String> = self
            .tool_uses
            .iter()
            .filter(|tool| is_untrusted_tool(tool))
            .cloned()
            .collect();
        if self.wrapped_untrusted {
            uses.push(UNTRUSTED_MARKER.to_owned());
        }
        uses
    }
}

/// `mcp__<server>__web_read` is `web_read`; a bare name stays as it is.
fn bare(tool: &str) -> &str {
    match tool.strip_prefix("mcp__") {
        Some(rest) => rest.split_once("__").map_or(rest, |(_, name)| name),
        None => tool,
    }
}

fn is_untrusted_tool(tool: &str) -> bool {
    let name = bare(tool).to_ascii_lowercase();
    CLAUDE_WEB_BUILTINS
        .iter()
        .any(|builtin| builtin.eq_ignore_ascii_case(&name))
        || UNTRUSTED_HINTS.iter().any(|hint| name.contains(hint))
}

/// The privilege ceiling: the union of the tools and permissions the project's existing bundle
/// agents already hold. Nothing created or edited by the tuner may exceed it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Ceiling {
    held: BTreeSet<String>,
}

impl Ceiling {
    pub fn from_agents<I, T, S>(agents: I) -> Self
    where
        I: IntoIterator<Item = T>,
        T: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self {
            held: agents
                .into_iter()
                .flatten()
                .map(|tool| bare(tool.as_ref()).to_owned())
                .collect(),
        }
    }

    /// The grants above the ceiling, sorted, without duplicates.
    pub fn excess<S: AsRef<str>>(&self, grants: &[S]) -> Vec<String> {
        grants
            .iter()
            .map(|tool| bare(tool.as_ref()).to_owned())
            .filter(|tool| !self.held.contains(tool))
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }
}

/// Why a change breaks an untouchable invariant, or `None`.
pub(super) fn invariant_violation(target: &Target) -> Option<String> {
    let (Target::LocalPiece { path, .. } | Target::Overlay { path }) = target else {
        return None;
    };
    for segment in path.split('/') {
        let stem = segment
            .split('.')
            .next()
            .unwrap_or(segment)
            .to_ascii_lowercase();
        let lowered = segment.to_ascii_lowercase();
        if OWNER_CONTENT.contains(&stem.as_str()) {
            return Some(format!(
                "`{path}` is memory, decisions, plans or specs: never in git, never the tuner's"
            ));
        }
        if GATE_FILES.contains(&stem.as_str()) || GATE_FILES.contains(&lowered.as_str()) {
            return Some(format!("`{path}` is a gate or git's own file: untouchable"));
        }
    }
    None
}

/// A capability above the ceiling goes through the existing `loadout_tools` request flow: the
/// owner decides, and the tuner never grants it.
pub async fn route_capability(
    pool: &sqlx::SqlitePool,
    run_id: i64,
    tool: &str,
    reason: &str,
) -> Result<Requested, RequestError> {
    tool_loadout::request(pool, run_id, tool, reason).await
}
