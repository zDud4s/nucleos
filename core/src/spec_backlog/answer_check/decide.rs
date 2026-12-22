//! The safety gate: a verdict closes nothing unless it is `ANSWERED`, `high`, and its quote is
//! literally in the text (whitespace-normalised, >= 20 useful chars).

use sha2::{Digest, Sha256};

use super::request::{Confidence, Kind, Verdict};
use super::sections::split_sections;

/// A quote with fewer useful (alphanumeric) chars than this proves nothing.
pub const MIN_QUOTE_CHARS: usize = 20;

/// Text a quote may come from: the spec file, or an answered decision on rule 4.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Source<'a> {
    /// Spec path or decision id, echoed in the outcome.
    pub location: &'a str,
    pub text: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Close with `rule:answered_in_spec`; store `section_hash` so a reopen is honoured.
    Close {
        value: String,
        quote: String,
        section: String,
        section_hash: String,
        location: String,
    },
    /// Leave the question open and attach this suggestion (`SUPERSEDED` never closes).
    Propose {
        quote: String,
        section: String,
        location: String,
    },
    Leave,
}

fn squash(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether `quote` is a substring of `text` after whitespace normalisation on both sides, and
/// carries at least `MIN_QUOTE_CHARS` alphanumeric chars.
pub fn verify_quote(quote: &str, text: &str) -> bool {
    let q = squash(quote);
    q.chars().filter(|c| c.is_alphanumeric()).count() >= MIN_QUOTE_CHARS
        && squash(text).contains(&q)
}

/// The heading of the section of `text` that contains `quote` (empty before the first `##`), and
/// the hash of that section's normalised text. `None` when no single section holds the quote.
pub fn quote_section(quote: &str, text: &str) -> Option<(String, String)> {
    let q = squash(quote);
    split_sections(text)
        .into_iter()
        .find(|s| squash(&s.body).contains(&q))
        .map(|s| (s.heading.clone(), section_hash_of(&s.body)))
}

fn section_hash_of(body: &str) -> String {
    let digest = Sha256::digest(squash(body).as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hash of the normalised text of the section titled `heading` in `text`, `None` when absent.
/// A reopened question is reclassified only when this differs from the stored `section_hash`.
pub fn section_hash(text: &str, heading: &str) -> Option<String> {
    split_sections(text)
        .into_iter()
        .find(|s| s.heading.trim().eq_ignore_ascii_case(heading.trim()))
        .map(|s| section_hash_of(&s.body))
}

/// Applies the §6 decision rule. The quote is searched in each source in order; the first that
/// holds it wins. The section is the one that really contains the quote, not the model's label.
pub fn decide(verdict: &Verdict, sources: &[Source<'_>]) -> Decision {
    if !matches!(verdict.kind, Kind::Answered | Kind::Superseded)
        || verdict.confidence != Confidence::High
    {
        return Decision::Leave;
    }
    let Some(quote) = verdict.quote.as_deref() else {
        return Decision::Leave;
    };
    let Some(src) = sources.iter().find(|s| verify_quote(quote, s.text)) else {
        return Decision::Leave;
    };
    // A quote that spans two sections is real text but has no single section to hash.
    let Some((section, hash)) = quote_section(quote, src.text) else {
        return Decision::Leave;
    };
    let location = src.location.to_string();
    match (verdict.kind, verdict.value.as_deref()) {
        (Kind::Answered, Some(value)) => Decision::Close {
            value: value.to_string(),
            quote: squash(quote),
            section,
            section_hash: hash,
            location,
        },
        (Kind::Superseded, _) => Decision::Propose {
            quote: squash(quote),
            section,
            location,
        },
        _ => Decision::Leave,
    }
}

/// Whether a high-confidence verdict named a quote that no source holds (the `quote_not_found`
/// metric of §8).
pub fn quote_not_found(verdict: &Verdict, sources: &[Source<'_>]) -> bool {
    matches!(verdict.kind, Kind::Answered | Kind::Superseded)
        && verdict
            .quote
            .as_deref()
            .is_none_or(|q| !sources.iter().any(|s| verify_quote(q, s.text)))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPEC: &str = "# T\n\n## 0.1\nOD-R3: no relocation of CARGO_HOME,\n  opt-in per project.\n\n## 9\nOther text that is long enough.\n";

    fn v(kind: Kind, conf: Confidence, quote: &str) -> Verdict {
        Verdict {
            kind,
            quote: Some(quote.into()),
            value: Some("no relocation".into()),
            section: None,
            confidence: conf,
        }
    }

    fn src() -> Vec<Source<'static>> {
        vec![Source {
            location: "spec.md",
            text: SPEC,
        }]
    }

    const Q: &str = "no relocation of CARGO_HOME, opt-in per project.";

    #[test]
    fn quote_matches_across_whitespace_differences() {
        assert!(verify_quote(Q, SPEC));
        assert!(verify_quote(
            "no relocation of   CARGO_HOME,\nopt-in per project.",
            SPEC
        ));
    }

    #[test]
    fn short_or_missing_quotes_are_rejected() {
        assert!(!verify_quote("", SPEC));
        assert!(!verify_quote("opt-in", SPEC));
        assert!(!verify_quote(
            "no relocation of CARGO_HOME, but invented",
            SPEC
        ));
    }

    #[test]
    fn answered_high_verified_closes_with_the_real_section() {
        match decide(&v(Kind::Answered, Confidence::High, Q), &src()) {
            Decision::Close {
                section,
                section_hash,
                location,
                ..
            } => {
                assert_eq!(section, "0.1");
                assert_eq!(location, "spec.md");
                assert_eq!(Some(section_hash), super::section_hash(SPEC, "0.1"));
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn confidence_below_high_never_closes() {
        for c in [Confidence::Medium, Confidence::Low] {
            assert_eq!(decide(&v(Kind::Answered, c, Q), &src()), Decision::Leave);
        }
    }

    #[test]
    fn invented_quote_never_closes_and_is_counted() {
        let bad = v(
            Kind::Answered,
            Confidence::High,
            "this sentence is nowhere in the spec",
        );
        assert_eq!(decide(&bad, &src()), Decision::Leave);
        assert!(quote_not_found(&bad, &src()));
    }

    #[test]
    fn superseded_only_proposes() {
        let d = decide(&v(Kind::Superseded, Confidence::High, Q), &src());
        assert!(matches!(d, Decision::Propose { .. }));
        let d = decide(&v(Kind::Superseded, Confidence::Medium, Q), &src());
        assert_eq!(d, Decision::Leave);
    }

    #[test]
    fn open_and_unsure_leave() {
        for k in [Kind::Open, Kind::Unsure] {
            assert_eq!(decide(&v(k, Confidence::High, Q), &src()), Decision::Leave);
        }
    }

    #[test]
    fn section_hash_changes_with_the_section_text_only() {
        let edited = SPEC.replace("Other text", "Changed text");
        assert_eq!(section_hash(SPEC, "0.1"), section_hash(&edited, "0.1"));
        assert_ne!(section_hash(SPEC, "9"), section_hash(&edited, "9"));
        assert_eq!(section_hash(SPEC, "nope"), None);
    }
}
