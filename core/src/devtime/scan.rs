//! Read-only discovery of transcript files for the devtime ingestion cycle: walks the projects
//! directory, reads agent meta files, finds a session's `cwd` in a transcript head (with a
//! process-level cache), and keys files for `devtime_files`. Writes nothing.

use crate::devtime::store as devtime_store;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::SystemTime;

/// How far into a transcript the first record carrying a `cwd` is looked for.
const CWD_SCAN_BYTES: u64 = 1024 * 1024;

/// The key a transcript is stored under in `devtime_files`.
pub fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

pub(super) fn mtime_text(time: SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(time)
        .format("%Y-%m-%dT%H:%M:%S%.9fZ")
        .to_string()
}

// ---- walking ---------------------------------------------------------------------------------

pub(super) struct AgentMeta {
    pub(super) tool_use_id: Option<String>,
    pub(super) agent_type: Option<String>,
}

/// One transcript file found under the projects directory.
pub(super) struct Found {
    pub(super) path: PathBuf,
    /// The session's main transcript, which exists or not; where the session's cwd is looked for.
    pub(super) main: PathBuf,
    pub(super) session: String,
    /// `main` or `agent:<id>`.
    pub(super) lane: String,
    pub(super) meta: Option<AgentMeta>,
}

fn sorted_entries(dir: &Path) -> Vec<PathBuf> {
    let mut entries: Vec<PathBuf> = match std::fs::read_dir(dir) {
        Ok(read) => read
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .collect(),
        Err(_) => Vec::new(),
    };
    entries.sort();
    entries
}

/// Agent files whose launch link already sits on its attempt row, by [`path_key`]. Such a file needs
/// neither its meta read again nor the link re-applied. Without this every agent file would re-read
/// its meta and re-run the UPDATE on every cycle.
pub(super) fn settled_links() -> &'static Mutex<HashSet<String>> {
    static SETTLED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    SETTLED.get_or_init(Mutex::default)
}

fn link_settled(key: &str) -> bool {
    settled_links()
        .lock()
        .is_ok_and(|settled| settled.contains(key))
}

fn read_meta(path: &Path) -> Option<AgentMeta> {
    let value: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    let text = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    Some(AgentMeta {
        tool_use_id: text("toolUseId"),
        agent_type: text("agentType"),
    })
}

/// `projects_dir/*/<session>.jsonl` and `projects_dir/*/<session>/subagents/agent-<id>.jsonl`;
/// everything else is ignored. A session's main file sorts before its agent files.
pub(super) fn walk(projects_dir: &Path) -> Vec<Found> {
    let mut found = Vec::new();
    for project in sorted_entries(projects_dir) {
        if !project.is_dir() {
            continue;
        }
        for entry in sorted_entries(&project) {
            let Some(name) = entry.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if entry.is_dir() {
                let subagents = entry.join("subagents");
                let main = project.join(format!("{name}.jsonl"));
                for file in sorted_entries(&subagents) {
                    let Some(id) = file
                        .file_name()
                        .and_then(|n| n.to_str())
                        .and_then(|n| n.strip_prefix("agent-"))
                        .and_then(|n| n.strip_suffix(".jsonl"))
                    else {
                        continue;
                    };
                    if !file.is_file() {
                        continue;
                    }
                    let meta = if link_settled(&path_key(&file)) {
                        None
                    } else {
                        read_meta(&subagents.join(format!("agent-{id}.meta.json")))
                    };
                    found.push(Found {
                        lane: format!("agent:{id}"),
                        path: file,
                        main: main.clone(),
                        session: name.to_owned(),
                        meta,
                    });
                }
            } else if let Some(session) = name.strip_suffix(".jsonl")
                && entry.is_file()
            {
                found.push(Found {
                    session: session.to_owned(),
                    lane: "main".to_owned(),
                    main: entry.clone(),
                    path: entry,
                    meta: None,
                });
            }
        }
    }
    found.sort_by(|a, b| {
        (&a.main, a.lane != "main", &a.path).cmp(&(&b.main, b.lane != "main", &b.path))
    });
    found
}

/// The first `cwd` in the first megabyte of a transcript.
fn cwd_in(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut reader = BufReader::new(file.take(CWD_SCAN_BYTES));
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).ok()? == 0 {
            return None;
        }
        let Ok(Value::Object(record)) = serde_json::from_slice::<Value>(&line) else {
            continue;
        };
        if let Some(cwd) = record.get("cwd").and_then(Value::as_str)
            && !cwd.is_empty()
        {
            return Some(cwd.to_owned());
        }
    }
}

/// What a past scan of one transcript's head learned. A found `cwd` never changes, so it is kept
/// for good; a miss is only valid for the file length it was made at (the file may grow a `cwd`).
#[derive(Clone)]
enum CwdMemo {
    Found(String),
    Missing { len: u64 },
}

/// Process-level memory of the head scans, so an idle cycle does not reopen and re-parse up to a
/// megabyte of every transcript it walks past.
#[derive(Default)]
pub(super) struct CwdCache {
    memo: std::sync::Mutex<HashMap<PathBuf, CwdMemo>>,
    /// How many head scans actually ran; the tests read it.
    pub(super) scans: std::sync::atomic::AtomicUsize,
}

impl CwdCache {
    pub(super) fn global() -> &'static CwdCache {
        static CACHE: std::sync::OnceLock<CwdCache> = std::sync::OnceLock::new();
        CACHE.get_or_init(CwdCache::default)
    }

    /// The first `cwd` among the candidates, scanning one only when the cache cannot answer for it.
    pub(super) fn find(&self, paths: &[PathBuf]) -> Option<String> {
        for path in paths {
            let len = std::fs::metadata(path).map_or(0, |m| m.len());
            let known = self
                .memo
                .lock()
                .ok()
                .and_then(|memo| memo.get(path).cloned());
            match known {
                Some(CwdMemo::Found(cwd)) => return Some(cwd),
                Some(CwdMemo::Missing { len: seen }) if seen == len => continue,
                _ => {}
            }
            self.scans
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let found = cwd_in(path);
            if let Ok(mut memo) = self.memo.lock() {
                let entry = match &found {
                    Some(cwd) => CwdMemo::Found(cwd.clone()),
                    None => CwdMemo::Missing { len },
                };
                memo.insert(path.clone(), entry);
            }
            if found.is_some() {
                return found;
            }
        }
        None
    }
}

/// True when the stored state says this transcript was fully ingested at exactly this size and
/// mtime, so nothing in it can have changed since.
pub(super) fn is_unchanged(state: &devtime_store::FileState, size: i64, mtime: &str) -> bool {
    state.status == "ok" && state.size == size && state.mtime.as_deref() == Some(mtime)
}
