//! Picks the spec sections the classifier reads: split by `##`/`###`, score by lexical overlap with
//! the question, keep the best K within a character cap. No overlap means no model call.

use std::collections::HashSet;

/// Sections sent per question.
pub const TOP_K: usize = 3;
/// Cap on the section text in one request (chars).
pub const MAX_STATE_CHARS: usize = 6000;
/// Fewest distinct question terms a section must share to be sent.
pub const MIN_OVERLAP: usize = 2;

const STOPWORDS: &[&str] = &[
    "the", "and", "for", "that", "this", "with", "was", "are", "not", "from", "have", "has",
    "does", "how", "what", "which", "who", "when", "where", "should", "will", "can", "its", "into",
    "than", "then", "there", "their", "been", "but", "any", "all", "out", "que", "para", "com",
    "uma", "por", "como", "dos", "das", "mais", "nos", "nas", "ser", "foi", "são", "sao", "seu",
    "sua", "qual", "quais", "ele", "ela",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    /// The heading text without `#`; empty for the text before the first `##`.
    pub heading: String,
    pub body: String,
}

/// The spec title: the first `# ` heading, empty when there is none.
pub fn spec_title(spec: &str) -> String {
    spec.lines()
        .find_map(|l| l.strip_prefix("# "))
        .map(|t| t.trim().to_string())
        .unwrap_or_default()
}

fn heading_level(line: &str) -> Option<usize> {
    let hashes = line.chars().take_while(|c| *c == '#').count();
    ((2..=3).contains(&hashes) && line[hashes..].starts_with(' ')).then_some(hashes)
}

/// Splits the spec at every `##` and `###` line. Text before the first one is a section with an
/// empty heading. Lines inside fenced code blocks never start a section.
pub fn split_sections(spec: &str) -> Vec<Section> {
    let mut out: Vec<Section> = Vec::new();
    let mut heading = String::new();
    let mut body = String::new();
    let mut fenced = false;
    for line in spec.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        if !fenced && heading_level(line).is_some() {
            if !heading.is_empty() || !body.trim().is_empty() {
                out.push(Section {
                    heading: std::mem::take(&mut heading),
                    body: std::mem::take(&mut body),
                });
            }
            heading = line.trim_start_matches('#').trim().to_string();
            body.clear();
        } else {
            body.push_str(line);
            body.push('\n');
        }
    }
    if !heading.is_empty() || !body.trim().is_empty() {
        out.push(Section { heading, body });
    }
    out
}

/// Normalised terms: lowercase alphanumeric runs of 3+ chars, minus stopwords.
pub fn terms(text: &str) -> HashSet<String> {
    text.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3 && !STOPWORDS.contains(w))
        .map(str::to_string)
        .collect()
}

/// Number of distinct question terms found in the section (heading included).
pub fn overlap(question_terms: &HashSet<String>, section: &Section) -> usize {
    let section_terms = terms(&format!("{} {}", section.heading, section.body));
    question_terms.intersection(&section_terms).count()
}

fn cut_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// The sections to send for `question`: best `TOP_K` with overlap >= `MIN_OVERLAP`, ties by document
/// order, total text within `MAX_STATE_CHARS`. Empty means the caller must not call the model.
pub fn select_sections(question: &str, spec: &str) -> Vec<Section> {
    let q = terms(question);
    let mut scored: Vec<(usize, usize, Section)> = split_sections(spec)
        .into_iter()
        .enumerate()
        .map(|(i, s)| (overlap(&q, &s), i, s))
        .filter(|(score, _, _)| *score >= MIN_OVERLAP)
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    scored.truncate(TOP_K);
    let mut left = MAX_STATE_CHARS;
    let mut picked = Vec::new();
    for (_, _, mut s) in scored {
        if left == 0 {
            break;
        }
        s.body = cut_chars(&s.body, left);
        left -= s.body.chars().count();
        picked.push(s);
    }
    picked
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = "# Title\n\nintro\n\n## Disk floor\nThe disk floor is proportional to the volume.\n\n### Caps\nCaps per kind apply.\n\n## Unrelated\nnothing here\n";

    #[test]
    fn splits_on_two_and_three_hashes() {
        let heads: Vec<_> = split_sections(SPEC)
            .into_iter()
            .map(|s| s.heading)
            .collect();
        assert_eq!(heads, ["", "Disk floor", "Caps", "Unrelated"]);
        assert_eq!(spec_title(SPEC), "Title");
    }

    #[test]
    fn fenced_hashes_do_not_split() {
        let spec = "## A\n```\n## not a heading\n```\ntext\n";
        assert_eq!(split_sections(spec).len(), 1);
    }

    #[test]
    fn picks_overlapping_sections_only() {
        let picked = select_sections("What is the disk floor for the volume?", SPEC);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].heading, "Disk floor");
    }

    #[test]
    fn zero_overlap_selects_nothing() {
        assert!(select_sections("zebra giraffe habitat", SPEC).is_empty());
    }

    #[test]
    fn single_shared_term_is_below_the_minimum() {
        assert!(select_sections("volume giraffe", SPEC).is_empty());
    }

    #[test]
    fn keeps_at_most_k_and_respects_the_cap() {
        let mut spec = String::new();
        for i in 0..6 {
            spec.push_str(&format!("## S{i}\nalpha beta gamma {}\n", "x".repeat(4000)));
        }
        let picked = select_sections("alpha beta gamma", &spec);
        assert_eq!(picked.len(), 2);
        let total: usize = picked.iter().map(|s| s.body.chars().count()).sum();
        assert!(total <= MAX_STATE_CHARS);
    }
}
