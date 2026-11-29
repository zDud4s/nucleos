//! Registers the daemon's own `nucleos` stdio MCP server in a Codex `config.toml`.
//!
//! Only the `[mcp_servers.nucleos]` table is touched; every other key, table and comment stays as
//! the owner wrote it. The environment is listed by NAME only (`env_vars`), never by value. The
//! file is replaced atomically, and the original is kept once as `<name>.bak`.

use std::path::{Path, PathBuf};

use toml_edit::{Array, DocumentMut, Item, Table, value};

/// What `ensure_nucleos_mcp` did to the config file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// The `nucleos` table did not exist and was written.
    Added,
    /// The table existed with other values and was rewritten.
    Updated,
    /// The table already held the requested values; nothing was written.
    Unchanged,
}

/// `<path>` with `suffix` appended to its file name (`config.toml` -> `config.toml.tmp`).
fn sibling(path: &Path, suffix: &str) -> Result<PathBuf, String> {
    let name = path
        .file_name()
        .ok_or_else(|| "the config path has no file name".to_string())?;
    let mut name = name.to_os_string();
    name.push(suffix);
    Ok(path.with_file_name(name))
}

fn string_array(item: Option<&Item>) -> Option<Vec<String>> {
    item?
        .as_array()?
        .iter()
        .map(|v| v.as_str().map(str::to_string))
        .collect()
}

/// Sets `key` to a string array only when it does not already hold exactly `wanted`, so an
/// untouched key keeps its formatting.
fn set_array(table: &mut Table, key: &str, wanted: &[String]) {
    if string_array(table.get(key)).as_deref() == Some(wanted) {
        return;
    }
    let array: Array = wanted.iter().map(String::as_str).collect();
    table.insert(key, value(array));
}

fn set_string(table: &mut Table, key: &str, wanted: &str) {
    if table.get(key).and_then(Item::as_str) == Some(wanted) {
        return;
    }
    table.insert(key, value(wanted));
}

/// Makes `[mcp_servers.nucleos]` in `config_path` hold `command`, `args`, the `env_names` (names
/// only, when non-empty) and `default_tools_approval_mode = "approve"`. Idempotent. A missing
/// file is created; an unparsable one is left byte-for-byte as it was.
pub fn ensure_nucleos_mcp(
    config_path: &Path,
    command: &str,
    args: &[String],
    env_names: &[String],
) -> Result<Change, String> {
    let (original, existed) = match std::fs::read_to_string(config_path) {
        Ok(text) => (text, true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (String::new(), false),
        Err(e) => return Err(format!("cannot read the Codex config: {e}")),
    };
    let mut doc: DocumentMut = original.parse().map_err(|e: toml_edit::TomlError| {
        // `message()` alone: the error's Display quotes the offending line, which can be a value.
        format!(
            "invalid TOML in the Codex config: {}",
            e.message().replace('\n', "; ")
        )
    })?;

    let root = doc.as_table_mut();
    if root.get("mcp_servers").is_none() {
        let mut servers = Table::new();
        servers.set_implicit(true);
        root.insert("mcp_servers", Item::Table(servers));
    }
    let servers = root
        .get_mut("mcp_servers")
        .and_then(Item::as_table_mut)
        .ok_or_else(|| "`mcp_servers` is not a table".to_string())?;
    let had_server = servers.get("nucleos").is_some();
    if !had_server {
        servers.insert("nucleos", Item::Table(Table::new()));
    }
    let entry = servers
        .get_mut("nucleos")
        .and_then(Item::as_table_mut)
        .ok_or_else(|| "`mcp_servers.nucleos` is not a table".to_string())?;

    set_string(entry, "command", command);
    set_array(entry, "args", args);
    if !env_names.is_empty() {
        set_array(entry, "env_vars", env_names);
    }
    set_string(entry, "default_tools_approval_mode", "approve");

    let updated = doc.to_string();
    if updated == original && existed {
        return Ok(Change::Unchanged);
    }

    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create the Codex config directory: {e}"))?;
    }
    if existed {
        let backup = sibling(config_path, ".bak")?;
        if !backup.exists() {
            std::fs::copy(config_path, &backup)
                .map_err(|e| format!("cannot back up the Codex config: {e}"))?;
        }
    }
    let tmp = sibling(config_path, ".tmp")?;
    std::fs::write(&tmp, &updated).map_err(|e| format!("cannot write the Codex config: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp, config_path) {
        // Best effort: do not leave the temporary file behind.
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("cannot replace the Codex config: {e}"));
    }
    Ok(if had_server {
        Change::Updated
    } else {
        Change::Added
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args() -> Vec<String> {
        vec!["--mcp".to_string(), "serve".to_string()]
    }

    fn parse(path: &Path) -> DocumentMut {
        std::fs::read_to_string(path).unwrap().parse().unwrap()
    }

    #[test]
    fn adds_the_server_to_an_empty_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("codex").join("config.toml");
        let change = ensure_nucleos_mcp(&path, "nucleos-mcp", &args(), &[]).unwrap();
        assert_eq!(change, Change::Added);
        let doc = parse(&path);
        let entry = &doc["mcp_servers"]["nucleos"];
        assert_eq!(entry["command"].as_str(), Some("nucleos-mcp"));
        assert_eq!(string_array(entry.get("args")), Some(args()));
        assert_eq!(
            entry["default_tools_approval_mode"].as_str(),
            Some("approve")
        );
        assert!(entry.get("env_vars").is_none());
    }

    #[test]
    fn keeps_comments_and_other_servers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let original = "# my codex setup\nmodel_provider = \"x\"\n\n[model]\nname = \"gpt\" # inline\n\n[mcp_servers.other]\ncommand = \"other-bin\"\nargs = [\"a\"]\n";
        std::fs::write(&path, original).unwrap();
        let change = ensure_nucleos_mcp(&path, "nucleos-mcp", &args(), &[]).unwrap();
        assert_eq!(change, Change::Added);
        let after = std::fs::read_to_string(&path).unwrap();
        for line in original.lines() {
            assert!(after.contains(line), "line lost: {line:?}");
        }
        let doc = parse(&path);
        assert_eq!(
            doc["mcp_servers"]["other"]["command"].as_str(),
            Some("other-bin")
        );
        assert_eq!(
            doc["mcp_servers"]["nucleos"]["command"].as_str(),
            Some("nucleos-mcp")
        );
        let backup = dir.path().join("config.toml.bak");
        assert_eq!(std::fs::read_to_string(backup).unwrap(), original);
    }

    #[test]
    fn is_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[model]\nname = \"gpt\"\n").unwrap();
        let env = vec!["NUCLEOS_DAEMON_TOKEN".to_string()];
        assert_eq!(
            ensure_nucleos_mcp(&path, "nucleos-mcp", &args(), &env).unwrap(),
            Change::Added
        );
        let first = std::fs::read(&path).unwrap();
        assert_eq!(
            ensure_nucleos_mcp(&path, "nucleos-mcp", &args(), &env).unwrap(),
            Change::Unchanged
        );
        assert_eq!(std::fs::read(&path).unwrap(), first);
    }

    #[test]
    fn updates_a_stale_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "[mcp_servers.nucleos]\ncommand = \"old-bin\"\nstartup_timeout_sec = 30\n",
        )
        .unwrap();
        let change = ensure_nucleos_mcp(&path, "nucleos-mcp", &args(), &[]).unwrap();
        assert_eq!(change, Change::Updated);
        let doc = parse(&path);
        let entry = &doc["mcp_servers"]["nucleos"];
        assert_eq!(entry["command"].as_str(), Some("nucleos-mcp"));
        assert_eq!(entry["startup_timeout_sec"].as_integer(), Some(30));
        assert_eq!(
            entry["default_tools_approval_mode"].as_str(),
            Some("approve")
        );
    }

    #[test]
    fn refuses_an_unparsable_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let bad = "api_key = sk-SECRETVALUE123 oops\n";
        std::fs::write(&path, bad).unwrap();
        let err = ensure_nucleos_mcp(&path, "nucleos-mcp", &args(), &[]).unwrap_err();
        assert!(
            !err.contains("SECRETVALUE123"),
            "error leaked the file: {err}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), bad);
        assert!(!dir.path().join("config.toml.bak").exists());
        assert!(!dir.path().join("config.toml.tmp").exists());
    }

    #[test]
    fn writes_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(&path, "[model]\nname = \"gpt\"\n").unwrap();
        ensure_nucleos_mcp(&path, "nucleos-mcp", &args(), &[]).unwrap();
        assert!(!dir.path().join("config.toml.tmp").exists());
        // The target holds the complete new document, never a partial one.
        let doc = parse(&path);
        assert_eq!(doc["model"]["name"].as_str(), Some("gpt"));
        assert_eq!(
            doc["mcp_servers"]["nucleos"]["command"].as_str(),
            Some("nucleos-mcp")
        );
    }

    #[test]
    fn env_vars_hold_names_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let env = vec!["NUCLEOS_DAEMON_TOKEN".to_string()];
        ensure_nucleos_mcp(&path, "nucleos-mcp", &args(), &env).unwrap();
        let doc = parse(&path);
        assert_eq!(
            string_array(doc["mcp_servers"]["nucleos"].get("env_vars")),
            Some(env)
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("[mcp_servers.nucleos.env]"));
        assert!(!text.contains("env ="));
    }
}
