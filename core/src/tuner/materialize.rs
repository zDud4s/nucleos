//! §spec workflow-auto-afinacao §5.1-5.2, phase 4
//!
//! Materializes knowledge of kind `skill` or `subagent` into `.claude/skills` and `.claude/agents`
//! of a project, under the tuner's scope limits. The write goes through [`evaluate`] first: only an
//! `Apply` verdict reaches the disk; a proposal, a capability request or a rejection comes back as
//! the [`Outcome`] and nothing is written. Like the bundle materialize, a file edited by hand is
//! never overwritten: the tuner overwrites only what it wrote itself, told by the hash it recorded.

use std::io;
use std::path::Path;

use crate::knowledge::Kind;
use crate::workflows::hash_of;

use super::{Ceiling, Change, Evidence, PieceKind, ProposalReason, Target, Verdict, evaluate};
use crate::workflows::param_store::Mode;

/// A piece of knowledge, as the materializer needs it.
#[derive(Debug, Clone)]
pub struct Draft {
    pub kind: Kind,
    pub title: String,
    pub body: String,
    /// The tools the piece would hold. A subagent must name them: leaving them out would inherit
    /// every tool, which is the privilege escalation the ceiling forbids.
    pub grants: Vec<String>,
    /// The tool uses behind the knowledge, for the provenance gate.
    pub evidence: Evidence,
}

/// What came of one attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The file was written; `hash` is what to remember as "ours".
    Written { path: String, hash: String },
    /// The file already holds exactly this content.
    Unchanged { path: String },
    /// The file differs from what the tuner last wrote: someone edited it, so it stays.
    HandEdited { path: String },
    /// Never applied on its own; the owner approves.
    Proposal(ProposalReason),
    /// A tool above the ceiling: the `loadout_tools` request flow decides.
    CapabilityRequest(Vec<String>),
    /// Not allowed.
    Rejected(String),
    /// Prompt and memory knowledge never becomes a file here.
    NotMaterializable(Kind),
}

/// Lowercase ASCII, digits and single dashes; `None` when nothing is left.
pub fn slug(title: &str) -> Option<String> {
    let mut out = String::new();
    for ch in title.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_owned();
    (!out.is_empty()).then_some(out)
}

/// Where a draft lives, relative to the project root; `None` for a kind that is not a file.
pub fn target_path(kind: Kind, title: &str) -> Option<(PieceKind, String)> {
    let slug = slug(title)?;
    match kind {
        Kind::Skill => Some((PieceKind::Skill, format!(".claude/skills/{slug}/SKILL.md"))),
        Kind::Subagent => Some((PieceKind::Agent, format!(".claude/agents/{slug}.md"))),
        Kind::Prompt | Kind::Memory => None,
    }
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The file contents: front matter, then the body.
pub fn render(draft: &Draft) -> Option<String> {
    let name = slug(&draft.title)?;
    let mut out = format!(
        "---\nname: {name}\ndescription: {}\n",
        one_line(&draft.title)
    );
    if !draft.grants.is_empty() {
        let key = if draft.kind == Kind::Skill {
            "allowed-tools"
        } else {
            "tools"
        };
        out.push_str(&format!("{key}: {}\n", draft.grants.join(", ")));
    }
    out.push_str("---\n\n");
    out.push_str(draft.body.trim());
    out.push('\n');
    Some(out)
}

/// Run the gates and, only on `Apply`, write the file under `root`.
///
/// `last_hash` is the hash this function returned when it last wrote the file, if it did: a file
/// whose current hash is neither the new content's nor `last_hash` was edited by hand.
pub fn materialize(
    root: &Path,
    draft: &Draft,
    ceiling: &Ceiling,
    last_hash: Option<&str>,
) -> io::Result<Outcome> {
    let Some((piece, path)) = target_path(draft.kind, &draft.title) else {
        return Ok(match draft.kind {
            Kind::Skill | Kind::Subagent => {
                Outcome::Rejected("the title leaves no usable file name".into())
            }
            other => Outcome::NotMaterializable(other),
        });
    };
    if draft.kind == Kind::Subagent && draft.grants.is_empty() {
        return Ok(Outcome::Rejected(
            "a subagent must name its tools: omitting them inherits every tool".into(),
        ));
    }
    let change = Change {
        target: Target::LocalPiece {
            kind: piece,
            path: path.clone(),
        },
        evidence: draft.evidence.clone(),
        grants: draft.grants.clone(),
        mode: Mode::Auto,
        current: None,
        proposed: None,
    };
    match evaluate(&change, ceiling) {
        Verdict::Apply(_) => {}
        Verdict::Proposal(reason) => return Ok(Outcome::Proposal(reason)),
        Verdict::CapabilityRequest(tools) => return Ok(Outcome::CapabilityRequest(tools)),
        Verdict::Rejected(why) => return Ok(Outcome::Rejected(why)),
        Verdict::Suggestion { .. } => {
            return Ok(Outcome::Rejected("a piece is never a suggestion".into()));
        }
    }
    let Some(text) = render(draft) else {
        return Ok(Outcome::Rejected(
            "the title leaves no usable file name".into(),
        ));
    };
    let hash = hash_of(text.as_bytes());
    let target = root.join(&path);
    match std::fs::symlink_metadata(&target) {
        Err(_) => {}
        Ok(meta) if meta.is_file() => {
            let existing = hash_of(&std::fs::read(&target)?);
            if existing == hash {
                return Ok(Outcome::Unchanged { path });
            }
            if last_hash != Some(existing.as_str()) {
                return Ok(Outcome::HandEdited { path });
            }
        }
        Ok(_) => {
            return Ok(Outcome::Rejected(format!(
                "`{path}` exists and is not a file"
            )));
        }
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&target, text)?;
    Ok(Outcome::Written { path, hash })
}

#[cfg(test)]
mod tests;
