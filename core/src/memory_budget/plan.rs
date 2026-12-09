//! **Pure.** Splits a memory file into entries and decides which ones leave to fit a token budget.
//! No clock, no I/O: `now` and the usage table come in as arguments.

use super::usage::{Usage, UsageTable};
use sha2::{Digest, Sha256};

/// Marker that keeps an entry in the live file whatever its score.
pub const PIN_MARKER: &str = "<!-- pin -->";

/// The token estimate every budget is measured in: one token per four bytes, rounded up. Cheap,
/// deterministic and the same on every machine; the budget is a size bound, not a billing figure.
pub fn estimate_tokens(text: &str) -> usize {
    text.len().div_ceil(4)
}

/// One entry of a memory file: a `## ` section, or (in a file with no `## ` line) a top-level
/// `- `/`* ` bullet with its continuation lines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Stable id of the entry: a hash of its first line, so an edit below the title keeps its usage.
    pub key: String,
    /// The entry verbatim, trailing newline included.
    pub text: String,
}

impl Entry {
    fn new(text: String) -> Self {
        let first = text.lines().next().unwrap_or("");
        Entry {
            key: key_of(first),
            text,
        }
    }

    pub fn pinned(&self) -> bool {
        self.text.contains(PIN_MARKER)
    }

    pub fn tokens(&self) -> usize {
        estimate_tokens(&self.text)
    }
}

/// The key of an entry whose first line is `first_line` (case and surrounding space ignored).
pub fn key_of(first_line: &str) -> String {
    let digest = Sha256::digest(first_line.trim().to_lowercase().as_bytes());
    digest.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// A file split without loss: `preamble` + every entry's `text`, in order, is the original text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub preamble: String,
    pub entries: Vec<Entry>,
}

impl Parsed {
    pub fn render(&self) -> String {
        let mut out = self.preamble.clone();
        for e in &self.entries {
            out.push_str(&e.text);
        }
        out
    }
}

fn starts_entry(line: &str, heading_style: bool) -> bool {
    if heading_style {
        line.starts_with("## ")
    } else {
        line.starts_with("- ") || line.starts_with("* ")
    }
}

pub fn parse(text: &str) -> Parsed {
    let heading_style = text.lines().any(|l| l.starts_with("## "));
    let mut preamble = String::new();
    let mut entries: Vec<String> = Vec::new();
    let mut fenced = false;
    for line in text.split_inclusive('\n') {
        if line.starts_with("```") {
            fenced = !fenced;
        }
        if !fenced && starts_entry(line, heading_style) {
            entries.push(String::new());
        }
        match entries.last_mut() {
            Some(cur) => cur.push_str(line),
            None => preamble.push_str(line),
        }
    }
    Parsed {
        preamble,
        entries: entries.into_iter().map(Entry::new).collect(),
    }
}

/// Half-life of a reference, in days: a read a month ago counts half of one today.
pub const HALF_LIFE_DAYS: f64 = 30.0;

/// How much an entry earns its place: its reference count, decayed by the age of the last use.
/// An entry nothing ever referenced scores 0. Higher stays.
pub fn score(usage: Option<&Usage>, now_secs: i64) -> f64 {
    let Some(u) = usage else { return 0.0 };
    let age_days = (now_secs - u.last_used).max(0) as f64 / 86_400.0;
    f64::from(u.refs) * 0.5_f64.powf(age_days / HALF_LIFE_DAYS)
}

/// The outcome of one compaction: what stays and what leaves (in the order it left).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub kept: String,
    pub removed: Vec<Entry>,
    pub tokens_before: usize,
    pub tokens_after: usize,
}

/// Removes the lowest-scoring entries (ties: the earlier in the file leaves first) until the text
/// fits `budget` tokens. Pinned entries and the preamble never leave, so the result can stay over
/// budget when only they remain. A text already within budget comes back untouched.
pub fn compact(text: &str, usage: &UsageTable, budget: usize, now_secs: i64) -> Plan {
    let parsed = parse(text);
    let tokens_before = estimate_tokens(text);
    let mut total = tokens_before;
    let mut order: Vec<(usize, f64)> = parsed
        .entries
        .iter()
        .enumerate()
        .filter(|(_, e)| !e.pinned())
        .map(|(i, e)| (i, score(usage.get(&e.key), now_secs)))
        .collect();
    order.sort_by(|a, b| a.1.total_cmp(&b.1).then(a.0.cmp(&b.0)));
    let mut gone = vec![false; parsed.entries.len()];
    let mut removed = Vec::new();
    for (i, _) in order {
        if total <= budget {
            break;
        }
        total = total.saturating_sub(parsed.entries[i].tokens());
        gone[i] = true;
        removed.push(parsed.entries[i].clone());
    }
    let kept = Parsed {
        preamble: parsed.preamble,
        entries: parsed
            .entries
            .into_iter()
            .zip(&gone)
            .filter(|(_, g)| !**g)
            .map(|(e, _)| e)
            .collect(),
    }
    .render();
    Plan {
        tokens_after: estimate_tokens(&kept),
        kept,
        removed,
        tokens_before,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> String {
        "# Memory\n\n## alpha\nfirst body line that is fairly long indeed\n\n## beta\nsecond body\n\n## gamma <!-- pin -->\nthird body\n"
            .to_string()
    }

    #[test]
    fn parse_is_lossless() {
        let t = sample();
        let p = parse(&t);
        assert_eq!(p.render(), t);
        assert_eq!(p.entries.len(), 3);
        assert_eq!(p.preamble, "# Memory\n\n");
    }

    #[test]
    fn bullet_files_split_on_top_level_bullets() {
        let t = "intro\n- one\n  cont\n- two\n";
        let p = parse(t);
        assert_eq!(p.entries.len(), 2);
        assert_eq!(p.render(), t);
    }

    #[test]
    fn under_budget_is_untouched() {
        let t = sample();
        let plan = compact(&t, &UsageTable::default(), 10_000, 0);
        assert_eq!(plan.kept, t);
        assert!(plan.removed.is_empty());
    }

    #[test]
    fn unused_leaves_first_and_used_stays() {
        let t = sample();
        let mut usage = UsageTable::default();
        usage.record(&key_of("## alpha"), 100);
        // budget forces exactly one removal: beta (unused, earliest unused) goes, alpha is used.
        let budget = estimate_tokens(&t) - 1;
        let plan = compact(&t, &usage, budget, 100);
        assert_eq!(plan.removed.len(), 1);
        assert!(plan.removed[0].text.starts_with("## beta"));
        assert!(plan.kept.contains("## alpha"));
        assert!(plan.tokens_after <= budget);
    }

    #[test]
    fn pinned_and_preamble_never_leave() {
        let t = sample();
        let plan = compact(&t, &UsageTable::default(), 0, 0);
        assert!(plan.kept.contains("## gamma"));
        assert!(plan.kept.starts_with("# Memory"));
        assert_eq!(plan.removed.len(), 2);
    }

    #[test]
    fn old_references_decay() {
        let fresh = Usage {
            refs: 1,
            last_used: 1_000_000,
        };
        let stale = Usage {
            refs: 1,
            last_used: 0,
        };
        let now = 1_000_000;
        assert!(score(Some(&fresh), now) > score(Some(&stale), now));
        assert_eq!(score(None, now), 0.0);
    }
}
