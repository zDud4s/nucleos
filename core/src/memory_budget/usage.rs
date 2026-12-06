//! The usage signal: per entry, how many times something referenced it and when last.
//! Briefs, recall and runs call [`UsageTable::record`] with the entry key (`plan::key_of` of its
//! first line); the table is a small JSON file next to the memory files in the state dir.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub refs: u32,
    /// Unix seconds of the latest reference.
    pub last_used: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageTable {
    entries: BTreeMap<String, Usage>,
}

impl UsageTable {
    pub fn get(&self, key: &str) -> Option<&Usage> {
        self.entries.get(key)
    }

    /// One more reference to `key`, made at `now_secs`.
    pub fn record(&mut self, key: &str, now_secs: i64) {
        let u = self.entries.entry(key.to_string()).or_insert(Usage {
            refs: 0,
            last_used: now_secs,
        });
        u.refs = u.refs.saturating_add(1);
        u.last_used = u.last_used.max(now_secs);
    }

    /// Reads the table; a missing or unreadable file is an empty table (no signal yet).
    pub fn load(path: &Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        let text = serde_json::to_string_pretty(self).map_err(std::io::Error::other)?;
        crate::project::state::write_atomically(path, &text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_counts_and_keeps_latest() {
        let mut t = UsageTable::default();
        t.record("k", 50);
        t.record("k", 10);
        let u = t.get("k").unwrap();
        assert_eq!((u.refs, u.last_used), (2, 50));
    }

    #[test]
    fn round_trips_and_missing_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("usage.json");
        assert_eq!(UsageTable::load(&p), UsageTable::default());
        let mut t = UsageTable::default();
        t.record("a", 1);
        t.save(&p).unwrap();
        assert_eq!(UsageTable::load(&p), t);
    }
}
