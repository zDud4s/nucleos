//! What counts as applied (spec C, decision 3): everything on the base branch or in any tag, plus
//! whatever a declared environment of the set holds. Everything else is a renumbering candidate.

use std::collections::BTreeSet;

use super::config::UniqueKeySet;

/// The file list read from one named environment (a ref the caller resolved).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvironmentFiles {
    pub name: String,
    pub files: Vec<String>,
}

/// Paths and keys known to be applied somewhere.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Applied {
    pub files: BTreeSet<String>,
    pub keys: BTreeSet<String>,
}

impl Applied {
    pub fn is_applied(&self, path: &str) -> bool {
        self.files.contains(&path.replace('\\', "/"))
    }
    pub fn is_key_applied(&self, key: &str) -> bool {
        self.keys.contains(key)
    }
}

/// PURE: the applied set of `set` from the base branch files, the files of every tag and the
/// files of the environments the set declares (other environments are ignored).
pub fn applied(
    set: &UniqueKeySet,
    base: &[String],
    tags: &[Vec<String>],
    environments: &[EnvironmentFiles],
) -> Applied {
    let declared = |e: &&EnvironmentFiles| set.environments.iter().any(|d| d.name == e.name);
    let sources = std::iter::once(base)
        .chain(tags.iter().map(Vec::as_slice))
        .chain(
            environments
                .iter()
                .filter(declared)
                .map(|e| e.files.as_slice()),
        );
    let regex = set.key_regex().ok();
    let mut out = Applied::default();
    for path in sources.flatten() {
        let path = path.replace('\\', "/");
        if !set.covers(&path) {
            continue;
        }
        if let Some(key) = regex
            .as_ref()
            .and_then(|re| super::detect::key_of(set, re, &path))
        {
            out.keys.insert(key);
        }
        out.files.insert(path);
    }
    out
}
