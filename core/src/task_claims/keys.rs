//! Canonical task keys.
//!
//! A fixed shape per kind -- no free text -- is what lets the daemon deduplicate: two agents that
//! describe the same failing test write the same key. Pure string work, no filesystem access, so it
//! behaves the same for a Windows path typed on a POSIX box in a test.
//!
//! | key | use |
//! |---|---|
//! | `master-red` | one live incident per project |
//! | `test:<path>::<name>` | one failing test |
//! | `file:<path>` | a bug localised in a file |
//! | `spec-item:<spec>#<n>` | an item of a spec checklist |
//! | `topic:<slug>` | last resort |
//! | `migration:<target>:<NNNN>` | two files with one migration number, 4 or 14 digits (daemon only) |
//! | `fmt:<target>:<crate>` | red formatting on the target (daemon only) |
//! | `conflict:<source>-><target>` | a branch that no longer merges (daemon only) |
//! | `direct-write:<target>` | the target advanced outside the queue (daemon only) |
//! | `ci-red:<branch>` | the CI of a pushed sha on the branch finished red (daemon only) |

use std::path::Path;

/// A normalised key. Only [`normalize`] and the store (reading a row back) build one.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Serialize)]
#[serde(transparent)]
pub struct TaskKey(pub(super) String);

impl TaskKey {
    /// The one incident key per project.
    pub fn master_red() -> Self {
        Self(super::MASTER_RED_KEY.to_owned())
    }

    /// The one `release-diverged` incident key per project.
    pub fn release_diverged() -> Self {
        Self("release-diverged".to_owned())
    }

    /// The `remote-diverged:<branch>` incident key: an automation's push found the remote branch on
    /// a line of history that neither contains nor is contained by the local green sha.
    pub fn remote_diverged(branch: &str) -> Self {
        Self(format!("remote-diverged:{branch}"))
    }

    /// The `ci-red:<branch>` incident key: the CI of a pushed sha finished red. `None` for an
    /// empty branch.
    pub fn ci_red(branch: &str) -> Option<Self> {
        normalize(&format!("ci-red:{branch}"), Path::new("/")).ok()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// True for the keys only the daemon opens: `master-red` and `migration:`, `fmt:`, `conflict:`,
    /// `direct-write:`, `release-diverged`, `remote-diverged:` and `ci-red:`.
    pub fn is_machine(&self) -> bool {
        matches!(
            self.prefix(),
            "master-red"
                | "migration"
                | "fmt"
                | "conflict"
                | "direct-write"
                | "release-diverged"
                | "remote-diverged"
                | "ci-red"
        )
    }

    /// The part before the first `:` (the whole key for `master-red`).
    pub fn prefix(&self) -> &str {
        self.0
            .split_once(':')
            .map_or(self.0.as_str(), |(prefix, _)| prefix)
    }

    /// The file the key points at, for the kinds that have one (`test`, `file`, `spec-item`).
    pub fn path(&self) -> Option<&str> {
        let (prefix, body) = self.0.split_once(':')?;
        match prefix {
            "test" => body.split_once("::").map(|(path, _)| path),
            "file" => Some(body),
            "spec-item" => body.split_once('#').map(|(path, _)| path),
            _ => None,
        }
    }
}

impl std::fmt::Display for TaskKey {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyError {
    Empty,
    UnknownPrefix(String),
    Malformed {
        prefix: String,
        expected: &'static str,
    },
    OutsideRoot(String),
}

impl std::fmt::Display for KeyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Empty => write!(formatter, "empty task key"),
            Self::UnknownPrefix(prefix) => write!(
                formatter,
                "unknown task key prefix '{prefix}' (use master-red, test:, file:, spec-item:, topic:, migration:, fmt:, conflict:, direct-write:, release-diverged, remote-diverged: or ci-red:)"
            ),
            Self::Malformed { prefix, expected } => {
                write!(formatter, "malformed '{prefix}' key: expected {expected}")
            }
            Self::OutsideRoot(path) => {
                write!(formatter, "path '{path}' is outside the project root")
            }
        }
    }
}

impl std::error::Error for KeyError {}

fn malformed(prefix: &str, expected: &'static str) -> KeyError {
    KeyError::Malformed {
        prefix: prefix.to_owned(),
        expected,
    }
}

/// Normalises `raw`: lowercase prefix, `\` to `/`, absolute paths made relative to `project_root`,
/// `.`/`..` resolved lexically, slug in `[a-z0-9-]`. Unknown prefixes are refused.
pub fn normalize(raw: &str, project_root: &Path) -> Result<TaskKey, KeyError> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(KeyError::Empty);
    }
    let (prefix, body) = match raw.split_once(':') {
        Some((prefix, body)) => (prefix.trim().to_ascii_lowercase(), body.trim()),
        None => (raw.to_ascii_lowercase(), ""),
    };
    let root = root_text(project_root);
    let key = match prefix.as_str() {
        "master-red" => {
            if !body.is_empty() {
                return Err(malformed(
                    "master-red",
                    "no body (the shas live in the detail)",
                ));
            }
            super::MASTER_RED_KEY.to_owned()
        }
        "file" => format!("file:{}", normalize_path_in(body, &root)?),
        "test" => {
            let (path, name) = body
                .split_once("::")
                .ok_or_else(|| malformed("test", "test:<path>::<name>"))?;
            let name = name.trim();
            if name.is_empty() {
                return Err(malformed(
                    "test",
                    "test:<path>::<name> with a non-empty name",
                ));
            }
            format!("test:{}::{name}", normalize_path_in(path.trim(), &root)?)
        }
        "spec-item" => {
            let (spec, index) = body
                .split_once('#')
                .ok_or_else(|| malformed("spec-item", "spec-item:<spec>#<n>"))?;
            let index: u32 = index
                .trim()
                .parse()
                .map_err(|_| malformed("spec-item", "a numeric item index after '#'"))?;
            format!(
                "spec-item:{}#{index}",
                normalize_path_in(spec.trim(), &root)?
            )
        }
        "topic" => format!(
            "topic:{}",
            slug(body).ok_or_else(|| malformed("topic", "a slug with letters or digits"))?
        ),
        "migration" => {
            const SHAPE: &str = "migration:<target>:<NNNN> with a numeric migration number";
            let (target, number) = body
                .rsplit_once(':')
                .ok_or_else(|| malformed("migration", SHAPE))?;
            let target = target.trim();
            // u64: a 14-digit timestamp id does not fit a u32.
            let number: u64 = number
                .trim()
                .parse()
                .map_err(|_| malformed("migration", SHAPE))?;
            if target.is_empty() {
                return Err(malformed("migration", SHAPE));
            }
            format!("migration:{target}:{number:04}")
        }
        "fmt" => {
            const SHAPE: &str = "fmt:<target>:<crate> with a crate of [a-z0-9_-]";
            let (target, krate) = body
                .rsplit_once(':')
                .ok_or_else(|| malformed("fmt", SHAPE))?;
            let target = target.trim();
            let krate = krate.trim().to_ascii_lowercase();
            let valid = !krate.is_empty()
                && krate
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-');
            if target.is_empty() || !valid {
                return Err(malformed("fmt", SHAPE));
            }
            format!("fmt:{target}:{krate}")
        }
        "conflict" => {
            const SHAPE: &str = "conflict:<source>-><target>";
            let (source, target) = body
                .split_once("->")
                .ok_or_else(|| malformed("conflict", SHAPE))?;
            let (source, target) = (source.trim(), target.trim());
            if source.is_empty() || target.is_empty() {
                return Err(malformed("conflict", SHAPE));
            }
            format!("conflict:{source}->{target}")
        }
        "direct-write" => {
            if body.is_empty() {
                return Err(malformed("direct-write", "direct-write:<target>"));
            }
            format!("direct-write:{body}")
        }
        "release-diverged" => {
            if !body.is_empty() {
                return Err(malformed("release-diverged", "no body (one per project)"));
            }
            "release-diverged".to_owned()
        }
        "remote-diverged" => {
            if body.is_empty() {
                return Err(malformed("remote-diverged", "remote-diverged:<branch>"));
            }
            format!("remote-diverged:{body}")
        }
        "ci-red" => {
            if body.is_empty() {
                return Err(malformed("ci-red", "ci-red:<branch>"));
            }
            format!("ci-red:{body}")
        }
        other => return Err(KeyError::UnknownPrefix(other.to_owned())),
    };
    Ok(TaskKey(key))
}

/// A path as the claims store keeps it: relative to the project root, `/`-separated, no `.`/`..`.
/// Also used for `guard_paths` and `hint_paths` coming from the agents.
pub fn normalize_path(raw: &str, project_root: &Path) -> Result<String, KeyError> {
    normalize_path_in(raw, &root_text(project_root))
}

fn root_text(root: &Path) -> String {
    let text = root.to_string_lossy().replace('\\', "/");
    strip_verbatim(&text).trim_end_matches('/').to_owned()
}

fn strip_verbatim(text: &str) -> &str {
    text.strip_prefix("//?/").unwrap_or(text)
}

fn is_drive(text: &str) -> bool {
    let bytes = text.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

fn normalize_path_in(raw: &str, root: &str) -> Result<String, KeyError> {
    let slashed = raw.trim().replace('\\', "/");
    let text = strip_verbatim(&slashed);
    if text.is_empty() {
        return Err(malformed("path", "a non-empty path"));
    }
    let relative = if text.starts_with('/') || is_drive(text) {
        strip_root(text, root).ok_or_else(|| KeyError::OutsideRoot(raw.to_owned()))?
    } else {
        text
    };
    let mut parts: Vec<&str> = Vec::new();
    for segment in relative.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                if parts.pop().is_none() {
                    return Err(KeyError::OutsideRoot(raw.to_owned()));
                }
            }
            other => parts.push(other),
        }
    }
    if parts.is_empty() {
        return Err(malformed("path", "a path below the project root"));
    }
    Ok(parts.join("/"))
}

/// `text` without the `root` prefix, when it is under it. Windows roots compare ignoring ASCII case;
/// a POSIX root is exact. `root-other` is not under `root`: the next character must be `/` or the end.
fn strip_root<'a>(text: &'a str, root: &str) -> Option<&'a str> {
    if root.is_empty() {
        return None;
    }
    let head = text.get(..root.len())?;
    let same = if is_drive(root) {
        head.eq_ignore_ascii_case(root)
    } else {
        head == root
    };
    if !same {
        return None;
    }
    let rest = &text[root.len()..];
    (rest.is_empty() || rest.starts_with('/')).then_some(rest)
}

fn slug(body: &str) -> Option<String> {
    let mut out = String::new();
    for character in body.chars().flat_map(char::to_lowercase) {
        if character.is_ascii_alphanumeric() {
            out.push(character);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    let out = out.trim_end_matches('-').to_owned();
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn key(raw: &str) -> Result<String, KeyError> {
        normalize(raw, Path::new("/repo")).map(|k| k.as_str().to_owned())
    }

    #[test]
    fn the_prefix_is_lowercased_and_master_red_takes_no_body() {
        assert_eq!(key("MASTER-RED").unwrap(), "master-red");
        assert_eq!(key("  master-red  ").unwrap(), "master-red");
        assert!(matches!(
            key("master-red:abc123"),
            Err(KeyError::Malformed { .. })
        ));
    }

    #[test]
    fn release_diverged_key_takes_no_body_and_is_machine() {
        assert_eq!(key("release-diverged").unwrap(), "release-diverged");
        assert_eq!(key("  RELEASE-DIVERGED ").unwrap(), "release-diverged");
        assert!(matches!(
            key("release-diverged:abc123"),
            Err(KeyError::Malformed { .. })
        ));
        let parsed = normalize("release-diverged", Path::new("/repo")).unwrap();
        assert!(parsed.is_machine(), "only the daemon opens it");
        assert_eq!(parsed.prefix(), "release-diverged");
        assert_eq!(parsed, TaskKey::release_diverged());
    }

    #[test]
    fn unknown_prefixes_and_empty_keys_are_refused() {
        assert_eq!(
            key("bug:foo"),
            Err(KeyError::UnknownPrefix("bug".to_owned()))
        );
        assert_eq!(
            key("nocolon"),
            Err(KeyError::UnknownPrefix("nocolon".to_owned()))
        );
        assert_eq!(key("   "), Err(KeyError::Empty));
    }

    #[test]
    fn paths_become_relative_slash_separated_and_lexically_resolved() {
        assert_eq!(key("file:/repo/core/a.rs").unwrap(), "file:core/a.rs");
        assert_eq!(key("File:.\\core\\\\a.rs").unwrap(), "file:core/a.rs");
        assert_eq!(key("file:core/../core/a.rs").unwrap(), "file:core/a.rs");
        assert!(matches!(
            key("file:/elsewhere/a.rs"),
            Err(KeyError::OutsideRoot(_))
        ));
        assert!(matches!(key("file:../a.rs"), Err(KeyError::OutsideRoot(_))));
        assert!(
            matches!(key("file:/repo"), Err(KeyError::Malformed { .. })),
            "the root is not a file"
        );
    }

    #[test]
    fn windows_roots_match_ignoring_case_and_the_verbatim_prefix() {
        let root = Path::new("C:\\Projects\\repo");
        let got = |raw: &str| normalize(raw, root).map(|k| k.as_str().to_owned());
        assert_eq!(
            got("file:C:\\Projects\\repo\\core\\src\\a.rs").unwrap(),
            "file:core/src/a.rs"
        );
        assert_eq!(got("file:c:\\projects\\REPO\\x.rs").unwrap(), "file:x.rs");
        assert_eq!(got("file://?/C:/Projects/repo/x.rs").unwrap(), "file:x.rs");
        assert!(matches!(
            got("file:C:\\Projects\\repo-other\\x.rs"),
            Err(KeyError::OutsideRoot(_))
        ));
    }

    #[test]
    fn test_keys_keep_the_test_name_exactly_and_normalize_only_the_path() {
        assert_eq!(
            key("TEST:core\\src\\a.rs::mod_x::It_Works").unwrap(),
            "test:core/src/a.rs::mod_x::It_Works"
        );
        assert!(matches!(
            key("test:core/a.rs"),
            Err(KeyError::Malformed { .. })
        ));
        assert!(matches!(
            key("test:core/a.rs::  "),
            Err(KeyError::Malformed { .. })
        ));
    }

    #[test]
    fn spec_item_keys_carry_a_numeric_index() {
        assert_eq!(
            key("spec-item:<state_dir>/specs/x.md#03").unwrap(),
            "spec-item:<state_dir>/specs/x.md#3"
        );
        assert!(matches!(
            key("spec-item:x.md#a"),
            Err(KeyError::Malformed { .. })
        ));
        assert!(matches!(
            key("spec-item:x.md"),
            Err(KeyError::Malformed { .. })
        ));
    }

    #[test]
    fn spec_item_key_keeps_a_state_dir_token_path() {
        assert_eq!(
            key("spec-item:<state_dir>/specs/x.md#03").unwrap(),
            "spec-item:<state_dir>/specs/x.md#3"
        );
    }

    #[test]
    fn topic_slugs_are_lowercase_ascii_with_single_dashes() {
        assert_eq!(
            key("topic:Fix the CI!!  now").unwrap(),
            "topic:fix-the-ci-now"
        );
        assert!(matches!(key("topic:!!!"), Err(KeyError::Malformed { .. })));
    }

    #[test]
    fn a_key_knows_its_prefix_and_its_path() {
        let test = normalize("test:core/a.rs::x", Path::new("/repo")).unwrap();
        assert_eq!((test.prefix(), test.path()), ("test", Some("core/a.rs")));
        let file = normalize("file:core/a.rs", Path::new("/repo")).unwrap();
        assert_eq!((file.prefix(), file.path()), ("file", Some("core/a.rs")));
        let red = TaskKey::master_red();
        assert_eq!((red.prefix(), red.path()), ("master-red", None));
        let spec = normalize("spec-item:s.md#2", Path::new("/repo")).unwrap();
        assert_eq!(spec.path(), Some("s.md"));
    }

    #[test]
    fn machine_keys_normalise_to_their_fixed_shape() {
        assert_eq!(
            key("MIGRATION: master : 276").unwrap(),
            "migration:master:0276"
        );
        assert_eq!(
            key("migration:master:20261221103005").unwrap(),
            "migration:master:20261221103005"
        );
        assert_eq!(key("fmt:master:Core").unwrap(), "fmt:master:core");
        assert_eq!(
            key("conflict: fix/a -> master ").unwrap(),
            "conflict:fix/a->master"
        );
    }

    #[test]
    fn malformed_machine_keys_say_what_is_expected() {
        assert!(matches!(
            key("migration:master:abc"),
            Err(KeyError::Malformed { .. })
        ));
        assert!(matches!(
            key("fmt:master:"),
            Err(KeyError::Malformed { .. })
        ));
        assert!(matches!(
            key("conflict:fix/a"),
            Err(KeyError::Malformed { .. })
        ));
    }

    #[test]
    fn remote_diverged_key_needs_a_branch_and_is_machine() {
        assert!(matches!(
            key("remote-diverged"),
            Err(KeyError::Malformed { .. })
        ));
        let diverged = normalize("remote-diverged:master", Path::new("/repo")).unwrap();
        assert_eq!(diverged.as_str(), "remote-diverged:master");
        assert!(diverged.is_machine());
        assert_eq!(diverged.prefix(), "remote-diverged");
        assert_eq!(TaskKey::remote_diverged("master"), diverged);
    }

    #[test]
    fn ci_red_key_takes_a_branch_body_and_is_machine() {
        assert_eq!(key("CI-RED:fix/x").unwrap(), "ci-red:fix/x");
        assert!(matches!(key("ci-red"), Err(KeyError::Malformed { .. })));
        assert!(matches!(key("ci-red:  "), Err(KeyError::Malformed { .. })));
        let red = normalize("ci-red:fix/x", Path::new("/repo")).unwrap();
        assert!(red.is_machine());
        assert_eq!(red.prefix(), "ci-red");
        assert_eq!(TaskKey::ci_red("fix/x"), Some(red));
        assert_eq!(TaskKey::ci_red(""), None);
    }

    #[test]
    fn unknown_prefix_message_lists_ci_red() {
        let message = key("nope:x").unwrap_err().to_string();
        assert!(message.contains("ci-red:"), "{message}");
    }

    #[test]
    fn is_machine_is_true_only_for_daemon_kinds() {
        let machine = |raw: &str| normalize(raw, Path::new("/repo")).unwrap().is_machine();
        assert!(machine("master-red"));
        assert!(machine("migration:master:276"));
        assert!(machine("fmt:master:core"));
        assert!(machine("conflict:a->master"));
        assert!(!machine("file:core/a.rs"));
        assert!(!machine("topic:x"));
    }

    #[test]
    fn direct_write_keys_normalise_and_are_machine_keys() {
        assert_eq!(
            key("DIRECT-WRITE:  master ").unwrap(),
            "direct-write:master"
        );
        assert!(matches!(
            key("direct-write:"),
            Err(KeyError::Malformed { .. })
        ));
        assert!(matches!(
            key("direct-write:   "),
            Err(KeyError::Malformed { .. })
        ));
        let written = normalize("direct-write:main", Path::new("/repo")).unwrap();
        assert_eq!((written.prefix(), written.path()), ("direct-write", None));
        assert!(written.is_machine());
    }

    #[test]
    fn normalize_path_serves_guard_and_hint_paths_too() {
        assert_eq!(
            normalize_path("\\repo\\core\\a.rs", Path::new("/repo")).unwrap(),
            "core/a.rs"
        );
        assert_eq!(
            normalize_path("core/a.rs", Path::new("/repo")).unwrap(),
            "core/a.rs"
        );
    }
}
