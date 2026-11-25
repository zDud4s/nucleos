//! Reading `memory.md` and `decisions.md` text into entries: the one-time import of the files that
//! predate the log, and the parsing the drift import reuses for hand edits.
//!
//! A memory line is `- YYYY-MM-DD [topic] fact`; a decision is a block that starts at a
//! `- Date: <value>` line (an empty value is the template, not a block) and runs to the next such
//! line. A non-empty memory line that does not parse becomes a `legacy` topic entry, verbatim.
//!
//! The round trip (file to entries to file) preserves the content of every line but not the layout:
//! entries come back ordered by `(date, index)` and blank lines between memory lines are dropped.

use std::collections::HashSet;

use sha2::{Digest, Sha256};
use sqlx::SqlitePool;

use super::entries::{self, Entry, EntryKind, InsertOutcome};

/// The topic of a memory line that did not parse.
pub const LEGACY_TOPIC: &str = "legacy";
/// The topic every decision carries.
pub const DECISION_TOPIC: &str = "decision";

/// One line (or decision block) read from a file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedLine {
    pub kind: EntryKind,
    /// `YYYY-MM-DD`.
    pub date: String,
    pub topic: String,
    pub body: String,
    /// 0-based position among the parsed lines of the file.
    pub index: usize,
}

type FactKey = (String, String, String);

impl ParsedLine {
    /// `<date>T00:00:00.<index:06>Z`: file order survives the `(created_at, entry_id)` sort.
    pub fn created_at(&self) -> String {
        format!("{}T00:00:00.{:06}Z", self.date, self.index)
    }

    /// Derived from the project, the kind and the normalized text, so a re-import never duplicates.
    pub fn entry_id(&self, project_id: &str) -> String {
        let mut h = Sha256::new();
        for part in [
            project_id,
            self.kind.as_str(),
            &self.date,
            &normalize(&self.topic),
            &normalize(&self.body),
        ] {
            h.update(part.as_bytes());
            h.update([0u8]);
        }
        let digest = h.finalize();
        digest[..16].iter().map(|b| format!("{b:02x}")).collect()
    }

    /// What makes two lines "the same fact": date, topic and body, normalized.
    pub fn key(&self) -> FactKey {
        fact_key(self.kind, &self.date, &self.topic, &self.body)
    }
}

/// A decision renders without its topic and parses back as `DECISION_TOPIC`, so the topic is not
/// part of a decision's key.
fn fact_key(kind: EntryKind, date: &str, topic: &str, body: &str) -> FactKey {
    let topic = if kind == EntryKind::Decision {
        String::new()
    } else {
        normalize(topic)
    };
    (date.to_owned(), topic, normalize(body))
}

/// What an import did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImportReport {
    pub imported: usize,
    /// Lines already present as an entry.
    pub skipped: usize,
    pub quarantined: usize,
}

/// Trimmed, internal whitespace collapsed, case kept.
pub fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn is_date(s: &str) -> bool {
    s.len() == 10
        && s.bytes().enumerate().all(|(i, b)| match i {
            4 | 7 => b == b'-',
            _ => b.is_ascii_digit(),
        })
}

/// The date an entry renders under: a decision's own `- Date:` field, else the day it was created.
pub fn entry_date(e: &Entry) -> String {
    if e.kind == EntryKind::Decision
        && let Some(v) = e.body.lines().next().and_then(date_field)
        && is_date(v)
    {
        return v.to_owned();
    }
    e.created_at.get(..10).unwrap_or("1970-01-01").to_owned()
}

/// The value of a `- Date: <value>` line cut to ten characters when those are a date, `None` when
/// the line is not one or the value is empty.
fn date_field(line: &str) -> Option<&str> {
    let v = line.strip_prefix("- Date:")?.trim();
    if v.is_empty() {
        return None;
    }
    Some(v.get(..10).filter(|d| is_date(d)).unwrap_or(v))
}

/// Splits a file into its header (trimmed at the end) and the text after it. Memory: the header runs
/// through the `## Entries` line, else up to the first `- ` line. Decisions: up to the first block.
pub fn split_header(kind: EntryKind, text: &str) -> (String, String) {
    let has_marker = kind == EntryKind::Memory && text.lines().any(|l| l.trim() == "## Entries");
    let mut offset = 0;
    for raw in text.split_inclusive('\n') {
        let line = raw.trim_end();
        let end = offset + raw.len();
        let cut = match kind {
            EntryKind::Memory if has_marker => (line.trim() == "## Entries").then_some(end),
            EntryKind::Memory => line.starts_with("- ").then_some(offset),
            EntryKind::Decision => date_field(line).is_some().then_some(offset),
        };
        if let Some(at) = cut {
            return (text[..at].trim_end().to_owned(), text[at..].to_owned());
        }
        offset = end;
    }
    (text.trim_end().to_owned(), String::new())
}

/// The lines of one file (header skipped) as parsed entries.
pub fn parse_lines(kind: EntryKind, text: &str) -> Vec<ParsedLine> {
    let (_, rest) = split_header(kind, text);
    match kind {
        EntryKind::Memory => parse_memory(&rest),
        EntryKind::Decision => parse_decisions(&rest),
    }
}

fn parse_memory_line(line: &str) -> Option<(String, String, String)> {
    let rest = line.strip_prefix("- ")?;
    let date = rest.get(..10).filter(|d| is_date(d))?;
    let rest = rest[10..].strip_prefix(" [")?;
    let (topic, body) = rest.split_once(']')?;
    let body = body.trim();
    if topic.is_empty() || topic.contains('[') || body.is_empty() {
        return None;
    }
    Some((date.to_owned(), topic.to_owned(), body.to_owned()))
}

fn parse_memory(rest: &str) -> Vec<ParsedLine> {
    let mut out: Vec<ParsedLine> = Vec::new();
    for line in rest
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
    {
        let (date, topic, body) = parse_memory_line(line).unwrap_or_else(|| {
            let date = out.last().map_or("1970-01-01", |p| p.date.as_str());
            (
                date.to_owned(),
                LEGACY_TOPIC.to_owned(),
                line.trim().to_owned(),
            )
        });
        out.push(ParsedLine {
            kind: EntryKind::Memory,
            date,
            topic,
            body,
            index: out.len(),
        });
    }
    out
}

fn parse_decisions(rest: &str) -> Vec<ParsedLine> {
    let mut blocks: Vec<Vec<&str>> = Vec::new();
    for line in rest.lines().map(str::trim_end) {
        if date_field(line).is_some() {
            blocks.push(vec![line]);
        } else if let Some(block) = blocks.last_mut() {
            block.push(line);
        }
    }
    let mut out: Vec<ParsedLine> = Vec::new();
    for block in blocks {
        let body = block.join("\n").trim_end().to_owned();
        let date = block
            .first()
            .and_then(|l| date_field(l))
            .filter(|d| is_date(d))
            .or_else(|| out.last().map(|p| p.date.as_str()))
            .unwrap_or("1970-01-01")
            .to_owned();
        out.push(ParsedLine {
            kind: EntryKind::Decision,
            date,
            topic: DECISION_TOPIC.to_owned(),
            body,
            index: out.len(),
        });
    }
    out
}

/// Where an imported entry goes: the write path of this machine's role (`entries::store_local`):
/// the central appends to its own log, a node queues the entry once linked.
async fn store(pool: &SqlitePool, e: &Entry) -> sqlx::Result<InsertOutcome> {
    entries::store_local(pool, e).await
}

/// The one-time import of a file's text, and the drift import after it: inserts the parsed lines
/// that are not already a live entry (same kind, date, topic and normalized body). A secret is
/// quarantined (as `insert_remote` does) and the rest still imports. Re-importing the same text adds
/// nothing.
pub async fn import_text(
    pool: &SqlitePool,
    project_id: &str,
    kind: EntryKind,
    text: &str,
    machine_id: &str,
) -> sqlx::Result<ImportReport> {
    let known: HashSet<FactKey> = entries::live(pool, project_id, kind)
        .await?
        .iter()
        .map(|e| fact_key(kind, &entry_date(e), &e.topic, &e.body))
        .collect();
    let mut report = ImportReport::default();
    for p in parse_lines(kind, text) {
        if known.contains(&p.key()) {
            report.skipped += 1;
            continue;
        }
        let entry = Entry {
            entry_id: p.entry_id(project_id),
            project_id: project_id.to_owned(),
            kind,
            origin_machine_id: machine_id.to_owned(),
            topic: p.topic.clone(),
            body: p.body.clone(),
            supersedes: Vec::new(),
            created_at: p.created_at(),
        };
        match store(pool, &entry).await? {
            InsertOutcome::New => report.imported += 1,
            InsertOutcome::Duplicate => report.skipped += 1,
            InsertOutcome::Quarantined => report.quarantined += 1,
        }
    }
    Ok(report)
}

/// The drift import of a read-only machine: every parsed line that is not already a live entry is
/// recorded in `context_quarantine` as `read_only` (id and kind, never the text) and nothing is
/// appended. Counts as quarantined.
pub async fn quarantine_text(
    pool: &SqlitePool,
    project_id: &str,
    kind: EntryKind,
    text: &str,
    machine_id: &str,
) -> sqlx::Result<ImportReport> {
    let known: HashSet<FactKey> = entries::live(pool, project_id, kind)
        .await?
        .iter()
        .map(|e| fact_key(kind, &entry_date(e), &e.topic, &e.body))
        .collect();
    let mut report = ImportReport::default();
    for p in parse_lines(kind, text) {
        if known.contains(&p.key()) {
            report.skipped += 1;
            continue;
        }
        sqlx::query(
            "INSERT OR IGNORE INTO context_quarantine              (item_id, project_id, kind, source, reason, created_at) VALUES (?, ?, ?, ?, ?, ?)",
        )
        .bind(p.entry_id(project_id))
        .bind(project_id)
        .bind(kind.as_str())
        .bind(machine_id)
        .bind(READ_ONLY_REASON)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await?;
        report.quarantined += 1;
    }
    Ok(report)
}

/// The `context_quarantine.reason` of a hand edit refused on a read-only machine.
pub const READ_ONLY_REASON: &str = "read_only";
