//! Bootstrap detection of unique-key sets: reads a repository, recognises its migration tool and
//! PROPOSES `unique_keys` sets for the owner to approve.
//!
//! Strictly read-only: nothing here writes, renames or edits a file, and timestamp ids are only
//! recommended. There is no code-level bootstrap proposal flow (bootstrap is a skill prompt), so
//! the entry point is [`propose`]; [`Proposal::render`] is the text the owner reads and
//! [`Proposal::project_json_fragment`] is what approving it would add to `project.json`.

mod recognise;
mod scan;

#[cfg(test)]
mod tests;

use std::path::Path;

use crate::unique_keys::{self, Kind, UniqueKeySet};

/// The advice about timestamp ids for one set. Never applied by anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recommendation {
    pub suggestion: String,
    /// Present only while the set is sequential.
    pub cost_of_staying_sequential: Option<String>,
}

/// One proposed set and the evidence for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedSet {
    pub set: UniqueKeySet,
    /// Every file the set catches, so the owner can spot a false positive.
    pub matched: Vec<String>,
    /// `None` for graph tools, whose revision ids are not ordered.
    pub recommendation: Option<Recommendation>,
    /// Anything the owner should know before approving.
    pub warnings: Vec<String>,
}

/// What bootstrap proposes for one repository.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Proposal {
    pub sets: Vec<ProposedSet>,
    pub notes: Vec<String>,
}

impl Proposal {
    /// The `{"unique_keys": [...]}` fragment the owner would add to `project.json`.
    pub fn project_json_fragment(&self) -> String {
        let sets: Vec<&UniqueKeySet> = self.sets.iter().map(|p| &p.set).collect();
        serde_json::to_string_pretty(&serde_json::json!({ "unique_keys": sets }))
            .unwrap_or_default()
    }

    /// The proposal as markdown, for owner approval.
    pub fn render(&self) -> String {
        let mut out = String::from(
            "# Proposed unique_keys (awaiting owner approval; no file has been changed)\n",
        );
        if self.sets.is_empty() {
            out.push_str("\nNothing to propose.\n");
        }
        for p in &self.sets {
            let kind = match p.set.kind {
                Kind::Timestamp => "timestamp",
                Kind::Graph => "graph",
                Kind::Sequential => "sequential",
            };
            out.push_str(&format!(
                "\n## {} ({}, {kind})\nPaths: {}\nKey: `{}`\nMatched files ({}):\n",
                p.set.name,
                p.set.tool,
                p.set.paths.join(", "),
                p.set.key,
                p.matched.len()
            ));
            for file in &p.matched {
                out.push_str(&format!("- {file}\n"));
            }
            if let Some(r) = &p.recommendation {
                out.push_str(&format!("Recommendation: {}\n", r.suggestion));
                if let Some(cost) = &r.cost_of_staying_sequential {
                    out.push_str(&format!("Cost of staying sequential: {cost}\n"));
                }
            }
            for warning in &p.warnings {
                out.push_str(&format!("Warning: {warning}\n"));
            }
        }
        for note in &self.notes {
            out.push_str(&format!("\nNote: {note}\n"));
        }
        if !self.sets.is_empty() {
            out.push_str(&format!(
                "\nIf approved, add to `.nucleos/workflow/project.json`:\n\n```json\n{}\n```\n",
                self.project_json_fragment()
            ));
        }
        out
    }
}

/// Reads the repository at `root` and proposes its unique-key sets. Sets already declared in
/// `project.json` (same paths) are left out. Errors only when `root` itself cannot be listed.
pub fn propose(root: &Path) -> std::io::Result<Proposal> {
    let repo = scan::Repo::read(root)?;
    let mut proposal = recognise::recognise(&repo);
    if !repo.unreadable.is_empty() {
        proposal.notes.push(format!(
            "could not list these directories, so they were not examined: {}",
            repo.unreadable.join(", ")
        ));
    }
    match unique_keys::load(root) {
        Ok(declared) => {
            proposal.sets.retain(|p| {
                let known = declared.iter().any(|d| d.paths == p.set.paths);
                if known {
                    proposal.notes.push(format!(
                        "{} is already declared in project.json; not proposed again",
                        p.set.paths.join(", ")
                    ));
                }
                !known
            });
        }
        Err(e) => proposal
            .notes
            .push(format!("the existing declaration could not be read: {e}")),
    }
    Ok(proposal)
}
