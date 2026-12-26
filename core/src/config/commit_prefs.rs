//! Personal commit preferences: the language of commit messages and whether attribution trailers
//! are refused. They belong to the person, never to a repository, so they are read from the
//! environment, the global git config and a user file outside every tree.
//!
//! Resolution, per preference, first hit wins:
//! 1. env `NUCLEOS_COMMIT_LANGUAGE` / `NUCLEOS_COMMIT_FORBID_ATTRIBUTION`;
//! 2. `git config --global nucleos.commit.language` / `nucleos.commit.forbidAttribution`;
//! 3. the user file `commit-prefs` (`key=value` lines) under `$XDG_CONFIG_HOME/nucleos/` or
//!    `~/.config/nucleos/` (Windows: `%APPDATA%\nucleos\`).
//!
//! Defaults: no language check, attribution allowed. Nothing here needs the daemon: the commit hook
//! reads the same three places. The `commit_prefs` settings document (editable from the shell)
//! mirrors itself into the user file on every write, so hook and daemon agree.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Env var of the language preference.
pub const ENV_LANGUAGE: &str = "NUCLEOS_COMMIT_LANGUAGE";
/// Env var of the attribution preference.
pub const ENV_FORBID_ATTRIBUTION: &str = "NUCLEOS_COMMIT_FORBID_ATTRIBUTION";
/// Global git config key of the language preference.
pub const GIT_LANGUAGE: &str = "nucleos.commit.language";
/// Global git config key of the attribution preference.
pub const GIT_FORBID_ATTRIBUTION: &str = "nucleos.commit.forbidAttribution";
/// File name of the user file.
pub const FILE_NAME: &str = "commit-prefs";
/// The trailer names refused when attribution is forbidden.
pub const ATTRIBUTION_TRAILERS: [&str; 1] = ["Co-Authored-By"];

/// The resolved preferences.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommitPrefs {
    /// Language commit messages are written in (`en`); `None` means no language is required.
    pub language: Option<String>,
    /// Refuse attribution trailers such as `Co-Authored-By`.
    pub forbid_attribution: bool,
}

impl CommitPrefs {
    /// The trailer names this person refuses: empty unless attribution is forbidden.
    pub fn forbidden_trailers(&self) -> Vec<String> {
        if self.forbid_attribution {
            ATTRIBUTION_TRAILERS
                .iter()
                .map(|t| (*t).to_owned())
                .collect()
        } else {
            Vec::new()
        }
    }

    /// Sentences for a prompt that tells an agent how to write commit messages; `None` when the
    /// person set no preference, so nothing is said.
    pub fn prompt_rules(&self) -> Option<String> {
        let mut rules = Vec::new();
        if let Some(language) = &self.language {
            rules.push(format!(
                "Write commit messages in this language: {language}."
            ));
        }
        if self.forbid_attribution {
            rules.push(format!(
                "Do not add attribution trailers ({}) to commit messages.",
                ATTRIBUTION_TRAILERS.join(", ")
            ));
        }
        (!rules.is_empty()).then(|| rules.join(" "))
    }

    /// The text of the user file for these preferences.
    pub fn render_file(&self) -> String {
        let mut text = String::new();
        if let Some(language) = &self.language {
            text.push_str(&format!("language={language}\n"));
        }
        text.push_str(&format!("forbid_attribution={}\n", self.forbid_attribution));
        text
    }
}

/// A value of a language preference: trimmed, empty is unset.
fn clean_language(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// `true/1/yes/on` and `false/0/no/off`, any case; anything else is not a value.
fn parse_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Some(true),
        "false" | "0" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// The preferences a `commit-prefs` file holds; each `None` when absent or unreadable.
pub fn parse_file(text: &str) -> (Option<String>, Option<bool>) {
    let mut language = None;
    let mut forbid = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match key.trim() {
            "language" => language = clean_language(value),
            "forbid_attribution" => forbid = parse_bool(value),
            _ => {}
        }
    }
    (language, forbid)
}

/// Resolution with the sources injected: `env` and `git` answer a variable or a config key.
pub fn resolve_from(
    env: &dyn Fn(&str) -> Option<String>,
    git: &dyn Fn(&str) -> Option<String>,
    file_text: Option<&str>,
) -> CommitPrefs {
    let (file_language, file_forbid) = file_text.map(parse_file).unwrap_or_default();
    let language = env(ENV_LANGUAGE)
        .as_deref()
        .and_then(clean_language)
        .or_else(|| git(GIT_LANGUAGE).as_deref().and_then(clean_language))
        .or(file_language);
    let forbid_attribution = env(ENV_FORBID_ATTRIBUTION)
        .as_deref()
        .and_then(parse_bool)
        .or_else(|| git(GIT_FORBID_ATTRIBUTION).as_deref().and_then(parse_bool))
        .or(file_forbid)
        .unwrap_or(false);
    CommitPrefs {
        language,
        forbid_attribution,
    }
}

/// Where the user file lives, or `None` when the platform names no config directory.
pub fn user_file_path() -> Option<PathBuf> {
    let non_empty = |name: &str| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|path| !path.as_os_str().is_empty())
    };
    let base = if cfg!(windows) {
        non_empty("APPDATA")?
    } else if let Some(xdg) = non_empty("XDG_CONFIG_HOME") {
        xdg
    } else {
        non_empty("HOME")?.join(".config")
    };
    Some(base.join("nucleos").join(FILE_NAME))
}

fn git_global(key: &str) -> Option<String> {
    let out = std::process::Command::new("git")
        .args(["config", "--global", "--get", key])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The preferences of this person right now, from the real environment, git config and user file.
pub fn resolve() -> CommitPrefs {
    let file = user_file_path().and_then(|path| std::fs::read_to_string(path).ok());
    resolve_from(
        &|name| std::env::var(name).ok(),
        &git_global,
        file.as_deref(),
    )
}

/// Writes the user file at `path`, creating its folder.
pub fn write_file_at(path: &Path, prefs: &CommitPrefs) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(path, prefs.render_file())
}

/// The `commit_prefs` settings document: two personal preferences, kept outside the repository.
#[derive(Debug, Clone, Default, Deserialize, Serialize, schemars::JsonSchema, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct CommitPrefsConfig {
    /// Language commit messages are written in, such as en. Empty means no language is required.
    pub language: Option<String>,
    /// Refuse attribution trailers such as Co-Authored-By in commit messages. Off by default.
    pub forbid_attribution: bool,
}

impl CommitPrefsConfig {
    /// Trims the language and turns an empty one into none; refuses a line break.
    pub fn validated(mut self) -> Result<Self, String> {
        self.language = match self.language.as_deref() {
            Some(text) if text.chars().any(char::is_control) => {
                return Err("the language must be one line of text".to_owned());
            }
            Some(text) => clean_language(text),
            None => None,
        };
        Ok(self)
    }

    /// The same values as resolved preferences.
    pub fn prefs(&self) -> CommitPrefs {
        CommitPrefs {
            language: self.language.clone(),
            forbid_attribution: self.forbid_attribution,
        }
    }
}

/// Mirrors a written (or deleted: defaults) document into the user file. Best effort: the setting is
/// already stored, so a failure only leaves the hook with the older file until the next write.
pub fn mirror_to_user_file(config: &CommitPrefsConfig) {
    let Some(path) = user_file_path() else {
        return;
    };
    if let Err(error) = write_file_at(&path, &config.prefs()) {
        tracing::warn!(path = %path.display(), %error, "could not write the commit-prefs user file");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn none(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn nothing_set_means_no_language_and_attribution_allowed() {
        let prefs = resolve_from(&none, &none, None);
        assert_eq!(prefs, CommitPrefs::default());
        assert!(prefs.forbidden_trailers().is_empty());
        assert_eq!(prefs.prompt_rules(), None);
    }

    #[test]
    fn env_beats_git_beats_file() {
        let file = "language=pt\nforbid_attribution=false\n";
        let git = |key: &str| match key {
            GIT_LANGUAGE => Some("fr".to_owned()),
            GIT_FORBID_ATTRIBUTION => Some("true".to_owned()),
            _ => None,
        };
        let from_git = resolve_from(&none, &git, Some(file));
        assert_eq!(from_git.language.as_deref(), Some("fr"));
        assert!(from_git.forbid_attribution);
        let env = |name: &str| match name {
            ENV_LANGUAGE => Some("en".to_owned()),
            ENV_FORBID_ATTRIBUTION => Some("off".to_owned()),
            _ => None,
        };
        let from_env = resolve_from(&env, &git, Some(file));
        assert_eq!(from_env.language.as_deref(), Some("en"));
        assert!(!from_env.forbid_attribution);
        let from_file = resolve_from(&none, &none, Some(file));
        assert_eq!(from_file.language.as_deref(), Some("pt"));
    }

    #[test]
    fn an_unreadable_value_falls_through_to_the_next_source() {
        let env = |name: &str| (name == ENV_FORBID_ATTRIBUTION).then(|| "maybe".to_owned());
        let prefs = resolve_from(&env, &none, Some("forbid_attribution=true"));
        assert!(prefs.forbid_attribution);
    }

    #[test]
    fn the_file_round_trips() {
        let prefs = CommitPrefs {
            language: Some("en".to_owned()),
            forbid_attribution: true,
        };
        let text = prefs.render_file();
        assert_eq!(text, "language=en\nforbid_attribution=true\n");
        assert_eq!(resolve_from(&none, &none, Some(&text)), prefs);
        assert_eq!(
            prefs.forbidden_trailers(),
            vec!["Co-Authored-By".to_owned()]
        );
    }

    #[test]
    fn the_document_normalises_the_language() {
        let blank = CommitPrefsConfig {
            language: Some("  ".to_owned()),
            forbid_attribution: false,
        };
        assert_eq!(blank.validated().unwrap().language, None);
        let bad = CommitPrefsConfig {
            language: Some("en\nx".to_owned()),
            forbid_attribution: false,
        };
        assert!(bad.validated().is_err());
    }
}
