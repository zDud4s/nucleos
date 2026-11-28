//! The devtime half of `SessionStart`: its own script, wired for every source but `compact` (which
//! stays the forwarding entry's). Whether a project is told anything is the daemon's opt-in.

use serde_json::{Map, Value};

use super::HOOK_INTERPRETER;

/// In the same git-hidden directory as the stop timer.
pub(super) const SCRIPT: &str = ".claude/hooks/nucleos/devtime_session.py";
/// What is left of `SCRIPT` once `wire_hook` has pointed the entry at the unit config dir.
const SCRIPT_TAIL: &str = "hooks/nucleos/devtime_session.py";
pub(super) const SOURCE: &str = include_str!("../../../hooks/devtime_session.py");

const MATCHER: &str = "startup|resume|clear";
/// Above the script's own budgets (8 s for the token, 8 s for the daemon).
const TIMEOUT_SECONDS: u64 = 20;

/// Adds the entry to the `SessionStart` list `wire_event` has already made, once.
pub(super) fn wire(hooks: &mut Map<String, Value>) {
    let Some(list) = hooks.get_mut("SessionStart").and_then(Value::as_array_mut) else {
        return;
    };
    let already = list.iter().any(|existing| {
        serde_json::to_string(existing).is_ok_and(|text| text.contains(SCRIPT_TAIL))
    });
    if !already {
        list.push(serde_json::json!({
            "matcher": MATCHER,
            "hooks": [{
                "type": "command",
                "command": format!("{HOOK_INTERPRETER} \"${{CLAUDE_PROJECT_DIR}}/{SCRIPT}\""),
                "timeout": TIMEOUT_SECONDS
            }]
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::super::wire_classifier_hook;
    use super::*;

    #[test]
    fn wiring_adds_the_devtime_entry_once_and_writes_its_script() {
        let root = tempfile::TempDir::new().unwrap();
        wire_classifier_hook(root.path()).unwrap();
        wire_classifier_hook(root.path()).unwrap();

        let config = crate::engines::unit_config::unit_config_dir(root.path());
        let settings: Value = serde_json::from_str(
            &std::fs::read_to_string(crate::engines::unit_config::settings_file(&config)).unwrap(),
        )
        .unwrap();
        let entries = settings["hooks"]["SessionStart"].as_array().unwrap();
        let ours: Vec<_> = entries
            .iter()
            .filter(|entry| serde_json::to_string(entry).unwrap().contains(SCRIPT_TAIL))
            .collect();
        assert_eq!(ours.len(), 1, "{entries:?}");
        assert_eq!(ours[0]["matcher"], MATCHER);
        assert_eq!(
            std::fs::read_to_string(config.join("hooks/nucleos/devtime_session.py")).unwrap(),
            SOURCE
        );
    }

    #[test]
    fn a_bundle_cannot_write_over_the_devtime_script() {
        assert!(crate::workflows::materialize::reserved(SCRIPT));
    }
}
