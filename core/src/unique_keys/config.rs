//! The `unique_keys` schema, declared in `.nucleos/workflow/project.json`:
//!
//! ```json
//! { "unique_keys": [ { "name": "migrations", "paths": ["core/migrations/*.sql"],
//!     "key": "^(\\d+)_", "compare": "numeric", "kind": "sequential", "tool": "sqlx",
//!     "environments": [ { "name": "prod", "ref": "origin/prod" } ] } ] }
//! ```

use std::path::Path;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// How two extracted keys are compared.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Compare {
    Numeric,
    String,
}

/// Decides the check and the recipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Timestamp,
    Graph,
    Sequential,
}

/// A declared place where migrations may already be applied (dev, staging, prod, a person's
/// branch). `git_ref` is where the caller reads its file list from; the detector never does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Environment {
    pub name: String,
    #[serde(default, rename = "ref", skip_serializing_if = "Option::is_none")]
    pub git_ref: Option<String>,
}

/// One declared set of unique keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UniqueKeySet {
    pub name: String,
    pub paths: Vec<String>,
    /// Regex with exactly one capture group, matched against the file's base name.
    pub key: String,
    pub compare: Compare,
    pub kind: Kind,
    #[serde(default = "unknown_tool")]
    pub tool: String,
    #[serde(default)]
    pub environments: Vec<Environment>,
}

fn unknown_tool() -> String {
    "unknown".to_owned()
}

impl UniqueKeySet {
    /// Compiles `key`; an error names the set and what is wrong.
    pub fn key_regex(&self) -> Result<Regex, String> {
        let re = Regex::new(&self.key)
            .map_err(|e| format!("unique_keys `{}`: bad key regex: {e}", self.name))?;
        if re.captures_len() != 2 {
            return Err(format!(
                "unique_keys `{}`: key regex needs exactly one capture group",
                self.name
            ));
        }
        Ok(re)
    }

    /// Whether `path` is one of this set's files.
    pub fn covers(&self, path: &str) -> bool {
        self.paths.iter().any(|g| super::glob::matches(g, path))
    }

    fn validate(&self) -> Result<(), String> {
        if self.name.trim().is_empty() {
            return Err("unique_keys: a set has an empty name".to_owned());
        }
        if self.paths.is_empty() {
            return Err(format!("unique_keys `{}`: paths is empty", self.name));
        }
        self.key_regex().map(|_| ())
    }
}

/// Reads the `unique_keys` array of a `project.json` body; absent means no sets.
pub fn parse_project_json(text: &str) -> Result<Vec<UniqueKeySet>, String> {
    let value: serde_json::Value =
        serde_json::from_str(text).map_err(|e| format!("project.json: {e}"))?;
    let Some(sets) = value.get("unique_keys") else {
        return Ok(Vec::new());
    };
    let sets: Vec<UniqueKeySet> =
        serde_json::from_value(sets.clone()).map_err(|e| format!("unique_keys: {e}"))?;
    for set in &sets {
        set.validate()?;
    }
    Ok(sets)
}

/// Loads the sets of the project rooted at `root` (`.nucleos/workflow/project.json`); a missing
/// file means no sets.
pub fn load(root: &Path) -> Result<Vec<UniqueKeySet>, String> {
    let file = root.join(".nucleos").join("workflow").join("project.json");
    match std::fs::read_to_string(&file) {
        Ok(text) => parse_project_json(&text),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("{}: {e}", file.display())),
    }
}
