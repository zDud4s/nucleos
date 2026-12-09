//! §spec workflow-auto-afinacao §5.1
//!
//! Tier classification by allow-list. What a change touches is named by a [`Target`]; only the
//! allow-listed kinds get tier 1 or 2, every shared or structural kind is tier 3, and a target that
//! cannot be named safely is rejected.

use crate::workflows::param_manifest::ParamDecl;

/// Whether `path` stays inside the project: relative, forward slashes, no drive letter, no empty,
/// `.` or `..` segment.
pub(super) fn contained(path: &str) -> bool {
    !path.is_empty()
        && !path.contains(['\\', ':'])
        && !path.starts_with('/')
        && path
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// How autonomous a change may be.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// A parameter the bundle declares.
    One,
    /// A piece local to the project.
    Two,
    /// Shared or structural: never autonomous.
    Three,
}

/// A piece of content local to the project.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PieceKind {
    Skill,
    Hook,
    Agent,
    MemoryEntry,
}

/// What is shared beyond the project, or structural.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedScope {
    BundleLibrary(String),
    MachineScope(String),
    OtherProject(String),
    PhaseStructure,
    Routing,
    DispatchTable,
}

/// What a change touches.
#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    /// A parameter the bundle's manifest declares.
    Param(ParamDecl),
    /// A new piece, or the text of an existing one, local to the project; the path is relative to
    /// the project's materialized directory.
    LocalPiece { kind: PieceKind, path: String },
    /// An overlay target: the project's own copy of a piece.
    Overlay { path: String },
    /// Source code of the project itself.
    ProjectCode { path: String },
    /// Shared or structural.
    Shared(SharedScope),
    /// A capability nothing in the project holds yet.
    NewCapability(String),
}

/// The classification of a target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Classified {
    Tier(Tier),
    Rejected(String),
}

/// Classify by allow-list: only the kinds named here are ever below tier 3.
pub fn classify(target: &Target) -> Classified {
    match target {
        Target::Param(decl) if decl.tier == 1 => Classified::Tier(Tier::One),
        // Declared, but the bundle reserves it for the owner.
        Target::Param(_) => Classified::Tier(Tier::Three),
        Target::LocalPiece { path, .. } | Target::Overlay { path } => {
            if contained(path) {
                Classified::Tier(Tier::Two)
            } else {
                Classified::Rejected(format!("path `{path}` is not inside the project"))
            }
        }
        Target::ProjectCode { .. } => Classified::Rejected("project code is never touched".into()),
        Target::Shared(_) | Target::NewCapability(_) => Classified::Tier(Tier::Three),
    }
}
