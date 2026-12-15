//! The independent reviewer of a spec's criteria: what it is shown, how it is asked, and how its
//! answer is read back.
//!
//! The reviewer is a fresh run with no tools, so everything it may judge from is embedded in its
//! prompt: the files the criteria name and the files the feature branch changed, numbered by line
//! and held to a size cap. When a cap cut something the prompt says so, and the reviewer is told
//! to answer `doubt` rather than assume.
//!
//! The evidence path ([`NoToolsReviewer::citing`]) shows only the line ranges the implementer's
//! report cites, and asks the reviewer to confirm or refute each criterion from them.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, PoisonError};

use super::audit::{self, CriterionReview, ReviewerAnswer, ReviewerRunner};
use super::daemon::{reviewer_run_request, run_no_tools};
use super::model::{Criterion, CriterionStatus, Question, Spec};
use super::verdict::ReviewerRun;
use crate::state::AppState;
use crate::tree_job::report::{CriterionEvidence, EvidenceRange};

/// Bytes of one file the reviewer is shown.
pub(super) const REVIEW_FILE_CAP: usize = 24 * 1024;
/// Bytes of all files together.
const REVIEW_TOTAL_CAP: usize = 160 * 1024;
/// A file larger than this is not even read.
const REVIEW_READ_LIMIT: u64 = 4 * 1024 * 1024;
/// Lines of context shown on each side of a cited range.
const CITED_CONTEXT: usize = 10;

/// One file as the reviewer sees it: numbered lines, so `path:line` evidence is exact.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ReviewFile {
    pub(super) path: String,
    pub(super) text: String,
}

/// What the reviewer is given to read, and whether anything was left out.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ReviewMaterial {
    pub(super) files: Vec<ReviewFile>,
    /// A cap cut something, a file was binary or too large, or the changed-file list could not be
    /// read: the reviewer may not have seen everything.
    pub(super) cut: bool,
}

/// File-looking tokens (`dir/name.ext`, `name.ext`, with an optional `:line`) in the criteria and
/// their verify hints, in order, once each. Whether a file exists is decided at read time.
pub(super) fn paths_named_by(criteria: &[Criterion]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    for criterion in criteria {
        let hint = criterion.verify_hint.as_deref().unwrap_or("");
        for token in criterion
            .text
            .split_whitespace()
            .chain(hint.split_whitespace())
        {
            let token = token
                .trim_matches(|c: char| {
                    matches!(
                        c,
                        '`' | '\'' | '"' | '(' | ')' | ',' | ';' | '[' | ']' | '<' | '>'
                    )
                })
                .trim_end_matches(['.', ':']);
            let token = match token.rsplit_once(':') {
                Some((path, line))
                    if !line.is_empty() && line.chars().all(|c| c.is_ascii_digit()) =>
                {
                    path
                }
                _ => token,
            };
            let token = token.replace('\\', "/");
            let token = token.strip_prefix("./").unwrap_or(&token).to_owned();
            let name = token.rsplit('/').next().unwrap_or("");
            let looks_like_file = name.rsplit_once('.').is_some_and(|(stem, ext)| {
                !stem.is_empty()
                    && (1..=5).contains(&ext.len())
                    && ext.chars().all(|c| c.is_ascii_alphanumeric())
            });
            if looks_like_file && !token.contains("://") && !found.contains(&token) {
                found.push(token);
            }
        }
    }
    found
}

/// `text` as numbered lines, whole lines only, at most `cap` bytes; the flag says a line was left out.
pub(super) fn numbered_prefix(text: &str, cap: usize) -> (String, bool) {
    let mut out = String::new();
    for (index, line) in text.lines().enumerate() {
        let row = format!("{}: {line}\n", index + 1);
        if out.len() + row.len() > cap {
            return (out, true);
        }
        out.push_str(&row);
    }
    (out, false)
}

/// The files the feature branch changed against the integration branch, or `None` when git could
/// not say.
async fn changed_files(worktree: &Path, integration: &str) -> Option<Vec<String>> {
    let output = crate::execution::worktree::git()
        .arg("-c")
        .arg("core.quotepath=false")
        .arg("-C")
        .arg(worktree)
        .arg("diff")
        .arg("--name-only")
        .arg(format!("{integration}...HEAD"))
        .output()
        .await
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect(),
    )
}

/// Reads, within the caps, the files the criteria name and then the files changed on the branch.
/// Paths that escape the worktree or do not exist are skipped.
pub(super) async fn gather_material(
    worktree: &Path,
    integration: &str,
    criteria: &[Criterion],
) -> ReviewMaterial {
    let mut cut = false;
    let mut wanted = paths_named_by(criteria);
    match changed_files(worktree, integration).await {
        Some(changed) => {
            for path in changed {
                if !wanted.contains(&path) {
                    wanted.push(path);
                }
            }
        }
        None => cut = true,
    }
    let mut files = Vec::new();
    let mut used = 0usize;
    for path in wanted {
        let Some(full) = audit::safe_relative_path(worktree, &path) else {
            continue;
        };
        let Ok(meta) = tokio::fs::metadata(&full).await else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if meta.len() > REVIEW_READ_LIMIT {
            cut = true;
            continue;
        }
        let Ok(bytes) = tokio::fs::read(&full).await else {
            continue;
        };
        if bytes.contains(&0) {
            cut = true;
            continue;
        }
        let remaining = REVIEW_TOTAL_CAP.saturating_sub(used);
        if remaining == 0 {
            cut = true;
            break;
        }
        let (text, file_cut) = numbered_prefix(
            &String::from_utf8_lossy(&bytes),
            REVIEW_FILE_CAP.min(remaining),
        );
        cut |= file_cut;
        used += text.len();
        files.push(ReviewFile { path, text });
    }
    ReviewMaterial { files, cut }
}

/// What the owner answered to this criterion's doubt, if they did.
fn owner_answer<'a>(criterion: &Criterion, answers: &'a [Question]) -> Option<&'a str> {
    let question = format!("Owner decision needed for criterion: {}", criterion.text);
    answers
        .iter()
        .find(|answer| answer.question == question)
        .and_then(|answer| answer.answer.as_deref())
}

pub(super) fn review_prompt(
    spec: &Spec,
    criteria: &[Criterion],
    material: &ReviewMaterial,
    answers: &[Question],
) -> String {
    let mut prompt = format!(
        "You are an independent reviewer of the spec `{}` ({}). You have no tools and cannot read \
         the repository: judge only from the file contents below (lines are numbered), and answer \
         `doubt` (the unknown answer) for any criterion this material does not prove.\n",
        spec.path, spec.title
    );
    if material.cut {
        prompt.push_str(
            "\nNOT EVERYTHING IS SHOWN: a size cap, a binary or oversized file, or an unreadable \
             change list left material out. For every criterion you cannot see the proof of, answer \
             `doubt`; never assume what you were not shown.\n",
        );
    }
    prompt.push_str(
        "\nThe daemon runs the project's test suite separately, so judge only what the files \
         show. For a criterion that also asks that tests pass, answer from the static part: \
         the test exists, with its file:line as evidence. Never answer `doubt` merely because \
         a test run is not visible to you.\n\
         \nA criterion that only asks for the test suite to pass has no other static part: when \
         test files are shown, answer `met` with the file:line of a test as evidence. The daemon \
         refuses to finish the spec unless its own run is green, so this `met` cannot pass a red \
         suite. Only when no test file is shown does such a criterion stay `doubt`.\n",
    );
    prompt.push_str("\nCriteria:\n");
    for criterion in criteria {
        prompt.push_str(&format!("{}. {}", criterion.ordinal, criterion.text));
        if let Some(hint) = &criterion.verify_hint {
            prompt.push_str(&format!(" (verify: {hint})"));
        }
        prompt.push('\n');
        if let Some(answer) = owner_answer(criterion, answers) {
            prompt.push_str(&format!("Owner answer: {answer}\n"));
        }
    }
    prompt.push_str("\nFiles (changed on the feature branch, or named by a criterion):\n");
    if material.files.is_empty() {
        prompt.push_str("(none could be shown)\n");
    }
    for file in &material.files {
        prompt.push_str(&format!("\n=== {} ===\n{}", file.path, file.text));
    }
    prompt.push_str(
        "\nAnswer with one JSON array and nothing else, one object per criterion: \
         {\"ordinal\": <number>, \"status\": \"met\" | \"unmet\" | \"doubt\", \
         \"evidence\": \"<path>:<line>\" or null}. `met` needs evidence naming a file and line.\n",
    );
    prompt
}

/// One cited range as the reviewer sees it: the range and its context, numbered by line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CitedExcerpt {
    pub cited: EvidenceRange,
    pub text: String,
}

/// What one criterion's citations give the reviewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CitedCriterion {
    pub ordinal: i64,
    /// At least one citation names lines that exist in the worktree.
    pub has_citation: bool,
    pub excerpts: Vec<CitedExcerpt>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CitedMaterial {
    /// One entry per criterion asked about, in their order.
    pub criteria: Vec<CitedCriterion>,
    /// A cap cut a cited range, or a cited file was binary or too large.
    pub cut: bool,
}

impl CitedMaterial {
    /// The ordinals with no valid citation: none given, or every one dropped.
    pub fn uncited(&self) -> Vec<i64> {
        self.criteria
            .iter()
            .filter(|criterion| !criterion.has_citation)
            .map(|criterion| criterion.ordinal)
            .collect()
    }
}

/// Lines `range` of a file with their context, numbered, at most `cap` bytes; the flag says a line
/// was left out by the cap.
fn excerpt(lines: &[&str], range: &EvidenceRange, cap: usize) -> (String, bool) {
    let first = (range.start as usize).saturating_sub(CITED_CONTEXT).max(1);
    let last = (range.end as usize)
        .saturating_add(CITED_CONTEXT)
        .min(lines.len());
    let mut out = String::new();
    for number in first..=last {
        let row = format!("{number}: {}\n", lines[number - 1]);
        if out.len() + row.len() > cap {
            return (out, true);
        }
        out.push_str(&row);
    }
    (out, false)
}

/// Reads the ranges `citations` gives for `criteria`, and nothing else. A citation to a missing
/// file or line, or to a path outside the worktree, is dropped as not cited.
pub async fn gather_cited(
    worktree: &Path,
    criteria: &[Criterion],
    citations: &[CriterionEvidence],
) -> CitedMaterial {
    let mut material = CitedMaterial::default();
    let mut used = 0usize;
    for criterion in criteria {
        let mut entry = CitedCriterion {
            ordinal: criterion.ordinal,
            has_citation: false,
            excerpts: Vec::new(),
        };
        // Collected first: a closure held across the reads below would cost the future its `Send`.
        let ranges: Vec<&EvidenceRange> = citations
            .iter()
            .filter(|citation| citation.ordinal == criterion.ordinal)
            .flat_map(|citation| &citation.ranges)
            .collect();
        for range in ranges {
            let Some(full) = audit::safe_relative_path(worktree, &range.path) else {
                continue;
            };
            let Ok(meta) = tokio::fs::metadata(&full).await else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if meta.len() > REVIEW_READ_LIMIT {
                material.cut = true;
                continue;
            }
            let Ok(bytes) = tokio::fs::read(&full).await else {
                continue;
            };
            if bytes.contains(&0) {
                material.cut = true;
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let lines: Vec<&str> = text.lines().collect();
            if range.start == 0 || range.end < range.start || range.end as usize > lines.len() {
                continue;
            }
            entry.has_citation = true;
            let remaining = REVIEW_TOTAL_CAP.saturating_sub(used);
            let (shown, cut) = excerpt(&lines, range, REVIEW_FILE_CAP.min(remaining));
            material.cut |= cut;
            used += shown.len();
            entry.excerpts.push(CitedExcerpt {
                cited: range.clone(),
                text: shown,
            });
        }
        material.criteria.push(entry);
    }
    material
}

/// The evidence path's prompt: each criterion with the ranges cited for it, and nothing else of the
/// repository.
pub fn cited_review_prompt(
    spec: &Spec,
    criteria: &[Criterion],
    material: &CitedMaterial,
    answers: &[Question],
) -> String {
    let mut prompt = format!(
        "You are an independent reviewer of the spec `{}` ({}). You have no tools and cannot read \
         the repository. The implementer cited, for each criterion, the lines that prove it; they \
         are shown below with a little context (lines are numbered). Confirm (`met`) or refute \
         (`unmet`) each criterion from those lines, and give the reason. Answer `doubt` only when \
         what is cited is not enough to decide.\n\
         \nThe daemon runs the project's test suite separately: never answer `doubt` merely \
         because a test run is not visible to you.\n",
        spec.path, spec.title
    );
    if material.cut {
        prompt.push_str(
            "\nNOT EVERYTHING CITED IS SHOWN: a size cap or a binary or oversized file left lines \
             out. Where you cannot see the proof, answer `doubt`.\n",
        );
    }
    prompt.push_str("\nCriteria:\n");
    for criterion in criteria {
        prompt.push_str(&format!("\n{}. {}", criterion.ordinal, criterion.text));
        if let Some(hint) = &criterion.verify_hint {
            prompt.push_str(&format!(" (verify: {hint})"));
        }
        prompt.push('\n');
        if let Some(answer) = owner_answer(criterion, answers) {
            prompt.push_str(&format!("Owner answer: {answer}\n"));
        }
        let cited = material
            .criteria
            .iter()
            .find(|cited| cited.ordinal == criterion.ordinal);
        match cited {
            Some(cited) if cited.has_citation => {
                for excerpt in &cited.excerpts {
                    prompt.push_str(&format!(
                        "=== {}:{}-{} (cited) ===\n{}",
                        excerpt.cited.path, excerpt.cited.start, excerpt.cited.end, excerpt.text
                    ));
                }
            }
            _ => prompt.push_str("No valid evidence was cited: answer `unmet`.\n"),
        }
    }
    prompt.push_str(
        "\nAnswer with one JSON array and nothing else, one object per criterion: \
         {\"ordinal\": <number>, \"status\": \"met\" | \"unmet\" | \"doubt\", \
         \"evidence\": \"<path>:<line>\" or null, \"reason\": \"<one sentence>\"}. `met` needs \
         evidence naming a cited file and line.\n",
    );
    prompt
}

/// One object of the reviewer's answer: the review and why.
struct ParsedReview {
    review: CriterionReview,
    reason: Option<String>,
}

/// Reads the reviewer's JSON array out of its text, tolerating a code fence around it.
fn parse_reviews(text: &str) -> Result<Vec<ParsedReview>, String> {
    let (Some(start), Some(end)) = (text.find('['), text.rfind(']')) else {
        return Err("the reviewer did not answer with a JSON array".to_owned());
    };
    if end < start {
        return Err("the reviewer did not answer with a JSON array".to_owned());
    }
    let items: Vec<serde_json::Value> = serde_json::from_str(&text[start..=end])
        .map_err(|error| format!("the reviewer's answer is not valid JSON: {error}"))?;
    Ok(items
        .iter()
        .filter_map(|item| {
            let ordinal = item.get("ordinal")?.as_i64()?;
            let status = item
                .get("status")
                .and_then(|status| status.as_str())
                .and_then(|status| match status {
                    "confirmed" => Some(CriterionStatus::Met),
                    "refuted" => Some(CriterionStatus::Unmet),
                    other => CriterionStatus::parse(other),
                })
                .unwrap_or(CriterionStatus::Doubt);
            let evidence = item
                .get("evidence")
                .and_then(|e| e.as_str())
                .map(str::to_owned);
            let reason = item
                .get("reason")
                .and_then(|reason| reason.as_str())
                .map(str::trim)
                .filter(|reason| !reason.is_empty())
                .map(str::to_owned);
            Some(ParsedReview {
                review: CriterionReview {
                    ordinal,
                    status,
                    evidence,
                },
                reason,
            })
        })
        .collect())
}

/// The independent reviewer: a fresh no-tools run, so it cannot write, and `audit` refuses it if
/// it turns out to belong to the spec's own lineage.
pub struct NoToolsReviewer<'a> {
    pub(super) state: &'a AppState,
    pub(super) cwd: &'a str,
    /// The checkout the spec is audited on (its feature branch, or the integration branch once
    /// the work landed), whose files are embedded in the prompt.
    pub(super) worktree: &'a Path,
    /// The revision the changed-file list is taken against (`<diff_base>...HEAD`): the integration
    /// branch for a feature branch, the landing merge's first parent for landed work.
    pub(super) diff_base: &'a str,
}

#[async_trait::async_trait]
impl ReviewerRunner for NoToolsReviewer<'_> {
    async fn review(&self, spec: &Spec, criteria: &[Criterion]) -> Result<ReviewerAnswer, String> {
        self.review_with_answers(spec, criteria, &[]).await
    }

    async fn review_with_answers(
        &self,
        spec: &Spec,
        criteria: &[Criterion],
        answers: &[Question],
    ) -> Result<ReviewerAnswer, String> {
        let material = gather_material(self.worktree, self.diff_base, criteria).await;
        let prompt = review_prompt(spec, criteria, &material, answers);
        let (run, parsed) = self.ask(spec, &prompt).await?;
        Ok(ReviewerAnswer {
            run,
            reviews: parsed.into_iter().map(|parsed| parsed.review).collect(),
        })
    }
}

impl<'a> NoToolsReviewer<'a> {
    /// This reviewer on the evidence path: shown only what `citations` cites, out of `worktree`.
    pub fn citing(self, citations: &'a [CriterionEvidence]) -> CitedReviewer<'a> {
        CitedReviewer {
            base: self,
            citations,
            reasons: Mutex::new(BTreeMap::new()),
        }
    }

    /// Runs the reviewer on `prompt` and reads back its answer and the run's lineage.
    async fn ask(
        &self,
        spec: &Spec,
        prompt: &str,
    ) -> Result<(ReviewerRun, Vec<ParsedReview>), String> {
        let request = reviewer_run_request(prompt, spec.project_id.as_deref(), Some(self.cwd));
        let (run_id, text) = run_no_tools(self.state, request).await?;
        let reviews = parse_reviews(&text)?;
        let numeric: i64 = run_id.parse().map_err(|_| format!("bad run id {run_id}"))?;
        let root =
            sqlx::query_scalar::<_, Option<i64>>("SELECT lineage_root_id FROM runs WHERE id = ?")
                .bind(numeric)
                .fetch_optional(&self.state.pool)
                .await
                .map_err(|error| error.to_string())?
                .flatten();
        let lineage_root_id = Some(root.unwrap_or(numeric).to_string());
        Ok((
            ReviewerRun {
                run_id,
                lineage_root_id,
            },
            reviews,
        ))
    }
}

/// [`NoToolsReviewer`] on the evidence path. Built with [`NoToolsReviewer::citing`].
pub struct CitedReviewer<'a> {
    base: NoToolsReviewer<'a>,
    citations: &'a [CriterionEvidence],
    reasons: Mutex<BTreeMap<i64, String>>,
}

impl CitedReviewer<'_> {
    /// The reason the reviewer gave for each ordinal in its last answer.
    pub fn reasons(&self) -> BTreeMap<i64, String> {
        self.reasons
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

#[async_trait::async_trait]
impl ReviewerRunner for CitedReviewer<'_> {
    async fn review(&self, spec: &Spec, criteria: &[Criterion]) -> Result<ReviewerAnswer, String> {
        self.review_with_answers(spec, criteria, &[]).await
    }

    async fn review_with_answers(
        &self,
        spec: &Spec,
        criteria: &[Criterion],
        answers: &[Question],
    ) -> Result<ReviewerAnswer, String> {
        let material = gather_cited(self.base.worktree, criteria, self.citations).await;
        let prompt = cited_review_prompt(spec, criteria, &material, answers);
        let (run, parsed) = self.base.ask(spec, &prompt).await?;
        *self.reasons.lock().unwrap_or_else(PoisonError::into_inner) = parsed
            .iter()
            .filter_map(|parsed| Some((parsed.review.ordinal, parsed.reason.clone()?)))
            .collect();
        Ok(ReviewerAnswer {
            run,
            reviews: parsed.into_iter().map(|parsed| parsed.review).collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec_backlog::model::{CriterionKind, Question, SpecKind, SpecStatus};

    fn spec() -> Spec {
        Spec {
            id: "spec-1".to_owned(),
            project_id: None,
            path: "<state_dir>/specs/example.md".to_owned(),
            title: "Example".to_owned(),
            content_sha: "sha-1".to_owned(),
            kind: SpecKind::Spec,
            status: SpecStatus::Extracted,
            status_reason: None,
            tree_id: None,
            tree_launched: false,
            last_audited_sha: None,
            created_at: "2026-10-31T00:00:00+00:00".to_owned(),
            updated_at: "2026-10-31T00:00:00+00:00".to_owned(),
        }
    }

    #[test]
    fn the_prompt_rests_a_suite_criterion_on_the_daemons_run() {
        let criteria = [Criterion {
            id: 1,
            spec_id: "spec-1".to_owned(),
            ordinal: 1,
            text: "The test suite passes".to_owned(),
            kind: CriterionKind::Test,
            verify_hint: Some("python -m unittest discover -s tests -t .".to_owned()),
            status: CriterionStatus::Open,
            evidence: None,
            reviewer_run_id: None,
            spec_sha: "sha-1".to_owned(),
            checked_at: None,
        }];
        let material = ReviewMaterial {
            files: vec![ReviewFile {
                path: "tests/test_example.py".to_owned(),
                text: "1: def test_example():\n".to_owned(),
            }],
            cut: false,
        };

        let prompt = review_prompt(&spec(), &criteria, &material, &[]);

        assert!(prompt.contains("answer `met`"), "{prompt}");
        assert!(
            prompt.contains("refuses to finish the spec unless its own run is green"),
            "{prompt}"
        );
        assert!(prompt.contains("doubt"), "{prompt}");
    }

    #[test]
    fn prompt_shows_owner_answer_but_requires_met_evidence() {
        let criterion = |ordinal: i64, text: &str| Criterion {
            id: ordinal,
            spec_id: "spec-1".to_owned(),
            ordinal,
            text: text.to_owned(),
            kind: CriterionKind::Behavior,
            verify_hint: None,
            status: CriterionStatus::Doubt,
            evidence: None,
            reviewer_run_id: None,
            spec_sha: "sha-1".to_owned(),
            checked_at: None,
        };
        let criteria = [
            criterion(1, "The widget renders"),
            criterion(2, "The widget scrolls"),
        ];
        let material = ReviewMaterial {
            files: Vec::new(),
            cut: false,
        };
        // An answered doubt, as `store::answered_audit_questions` returns it for the first
        // criterion only.
        let answers = [Question {
            id: "sq-1".to_owned(),
            spec_id: "spec-1".to_owned(),
            question: "Owner decision needed for criterion: The widget renders".to_owned(),
            answer: Some("Rendering is done by render_widget in src/ui.rs".to_owned()),
            status: "answered".to_owned(),
            created_at: "2026-10-31T00:00:00+00:00".to_owned(),
            answered_at: Some("2026-10-31T01:00:00+00:00".to_owned()),
        }];

        let prompt = review_prompt(&spec(), &criteria, &material, &answers);

        let first = prompt.find("1. The widget renders").expect(&prompt);
        let second = prompt.find("2. The widget scrolls").expect(&prompt);
        let shown = prompt
            .find("Owner answer: Rendering is done by render_widget in src/ui.rs")
            .expect(&prompt);
        // The answer sits under its own criterion and nowhere else.
        assert!(first < shown && shown < second, "{prompt}");
        assert_eq!(prompt.matches("Owner answer:").count(), 1, "{prompt}");
        // It is context only: `met` still needs a file and line.
        assert!(
            prompt.contains("`met` needs evidence naming a file and line"),
            "{prompt}"
        );
    }

    #[tokio::test]
    async fn review_prompt_shows_only_cited_ranges() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        let body: String = (1..=100).map(|n| format!("row-{n}-end\n")).collect();
        std::fs::write(dir.path().join("src/cited.rs"), &body).unwrap();
        std::fs::write(dir.path().join("src/other.rs"), "never-shown\n").unwrap();
        let criterion = |ordinal: i64, text: &str| Criterion {
            id: ordinal,
            spec_id: "spec-1".to_owned(),
            ordinal,
            text: text.to_owned(),
            kind: CriterionKind::Behavior,
            verify_hint: Some("src/other.rs".to_owned()),
            status: CriterionStatus::Open,
            evidence: None,
            reviewer_run_id: None,
            spec_sha: "sha-1".to_owned(),
            checked_at: None,
        };
        let criteria = [
            criterion(1, "The widget renders"),
            criterion(2, "The widget scrolls"),
        ];
        let cite = |ordinal: i64, path: &str, start: u32, end: u32| CriterionEvidence {
            ordinal,
            ranges: vec![EvidenceRange {
                path: path.to_owned(),
                start,
                end,
            }],
            tests: Vec::new(),
            commit: None,
        };
        let citations = [
            cite(1, "src/cited.rs", 50, 52),
            // Dropped: past the end, a missing file, outside the worktree.
            cite(2, "src/cited.rs", 90, 101),
            cite(2, "src/missing.rs", 1, 1),
            cite(2, "../cited.rs", 1, 1),
            // Of a criterion the reviewer is not asked about.
            cite(3, "src/other.rs", 1, 1),
        ];

        let material = gather_cited(dir.path(), &criteria, &citations).await;
        let prompt = cited_review_prompt(&spec(), &criteria, &material, &[]);

        assert_eq!(material.uncited(), vec![2]);
        assert!(
            prompt.contains("=== src/cited.rs:50-52 (cited) ==="),
            "{prompt}"
        );
        assert!(prompt.contains("40: row-40-end"), "{prompt}");
        assert!(prompt.contains("62: row-62-end"), "{prompt}");
        assert!(!prompt.contains("row-39-end"), "{prompt}");
        assert!(!prompt.contains("row-63-end"), "{prompt}");
        assert!(!prompt.contains("never-shown"), "{prompt}");
        assert!(!prompt.contains("missing.rs"), "{prompt}");
        assert_eq!(prompt.matches("(cited) ===").count(), 1, "{prompt}");
        assert!(!prompt.contains("\n3. "), "{prompt}");
        assert!(prompt.contains("No valid evidence was cited"), "{prompt}");
    }

    #[test]
    fn the_answer_carries_the_reason() {
        let parsed = parse_reviews(
            r#"[{"ordinal": 1, "status": "refuted", "evidence": null, "reason": "no test"},
                {"ordinal": 2, "status": "met", "evidence": "a.rs:1"}]"#,
        )
        .unwrap();

        assert_eq!(parsed[0].review.status, CriterionStatus::Unmet);
        assert_eq!(parsed[0].reason.as_deref(), Some("no test"));
        assert_eq!(parsed[1].review.status, CriterionStatus::Met);
        assert_eq!(parsed[1].reason, None);
    }
}
