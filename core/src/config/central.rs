//! The machine document `central` (`~/.nucleos/central.yaml`): what this machine decides about its
//! part in a central-and-nodes setup. Today one setting, where a first-time take clones a project.

use serde::Deserialize;

/// `~/.nucleos/central.yaml`: this machine's choices about the central and its projects.
#[derive(
    Debug, Clone, Default, Deserialize, serde::Serialize, schemars::JsonSchema, PartialEq, Eq,
)]
#[serde(default, deny_unknown_fields)]
pub struct CentralConfig {
    /// The folder a project taken for the first time is cloned into, as `<folder>/<project>`. Empty
    /// means `NucleOS/Projects` under the home folder. Must be an absolute path.
    pub clone_parent_dir: String,
}

/// A blank legacy `central.yaml` means the defaults.
pub fn parse_central_config(contents: &str) -> Result<CentralConfig, String> {
    if contents.trim().is_empty() {
        return Ok(CentralConfig::default());
    }
    serde_yaml::from_str(contents).map_err(|error| error.to_string())
}
