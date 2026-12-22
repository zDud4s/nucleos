//! Independent review and verification of extracted specs.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path};

use sqlx::SqlitePool;

mod evidence;
#[cfg(test)]
mod evidence_tests;

pub(super) use evidence::goal_lines;
pub use evidence::{EvidenceInput, tree_reports};

use super::model::{Criterion, CriterionStatus, Question, Spec, SpecKind, SpecStatus};
use super::store::{self, StoreError};
use super::verdict::{
    NotDoneReason, ReviewFacts, ReviewerRun, Verdict, VerifyState, done, weigh_doubts,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CriterionReview {
    pub ordinal: i64,
    pub status: CriterionStatus,
    pub evidence: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewerAnswer {
    pub run: ReviewerRun,
    pub reviews: Vec<CriterionReview>,
}

#[async_trait::async_trait]
pub trait ReviewerRunner: Send + Sync {
    async fn review(&self, spec: &Spec, criteria: &[Criterion]) -> Result<ReviewerAnswer, String>;

    async fn review_with_answers(
        &self,
        spec: &Spec,
        criteria: &[Criterion],
        _answers: &[Question],
    ) -> Result<ReviewerAnswer, String> {
        self.review(spec, criteria).await
    }

    /// The evidence the spec's tree cites, when this reviewer is to judge by it: the audit then asks
    /// it only about the criteria the evidence leaves open. Without it the reviewer sees everything.
    fn evidence(&self) -> Option<EvidenceInput<'_>> {
        None
    }
}

#[async_trait::async_trait]
pub trait VerifyRunner: Send + Sync {
    async fn verify(&self, spec: &Spec, criteria: &[Criterion]) -> VerifyState;
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpecLineage {
    pub run_ids: Vec<String>,
    pub lineage_roots: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuditReport {
    pub reviewer_run_id: String,
    pub verify: VerifyState,
    pub verdict: Verdict,
    pub status: SpecStatus,
}

#[derive(Debug)]
pub enum AuditError {
    Store(StoreError),
    NotFound(String),
    NotASpec(SpecKind),
    NoCriteria,
    StaleCriteria,
    Reviewer(String),
    ReviewerNotNew { run_id: String },
}

impl From<StoreError> for AuditError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// A write refused because the spec moved under the audit is a stale audit, not a store failure.
fn stale_or_store(error: StoreError) -> AuditError {
    match error {
        StoreError::Stale(_) => AuditError::StaleCriteria,
        other => AuditError::Store(other),
    }
}

pub(super) fn safe_relative_path(worktree: &Path, path: &str) -> Option<std::path::PathBuf> {
    let relative = Path::new(path);
    if relative.is_absolute()
        || path.is_empty()
        || relative
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return None;
    }
    Some(worktree.join(relative))
}

pub fn evidence_exists(worktree: &Path, evidence: &str) -> bool {
    let Some((path, target)) = evidence
        .rsplit_once(':')
        .or_else(|| evidence.rsplit_once('#'))
    else {
        return false;
    };
    let Some(file) = safe_relative_path(worktree, path) else {
        return false;
    };
    let Ok(contents) = fs::read_to_string(file) else {
        return false;
    };
    if evidence.contains(':') {
        return target
            .parse::<usize>()
            .ok()
            .is_some_and(|line| line > 0 && contents.lines().nth(line - 1).is_some());
    }
    if target.is_empty() {
        return false;
    }
    contents.lines().any(|line| {
        let line = line.trim_start();
        let name = line
            .strip_prefix("fn ")
            .or_else(|| line.strip_prefix("pub fn "));
        name.is_some_and(|name| {
            name.strip_prefix(target).is_some_and(|suffix| {
                suffix.starts_with('(') || suffix.starts_with('<') || suffix.starts_with(' ')
            })
        })
    })
}

/// The wording that makes a question this audit's own. Questions in any other wording belong to
/// other code, and the audit leaves them alone.
const DOUBT_QUESTION_PREFIX: &str = "Owner decision needed for criterion: ";

/// The wording of the one question an inconclusive audit puts to the owner about the whole spec.
const INCONCLUSIVE_QUESTION_PREFIX: &str = "Owner decision needed for an inconclusive spec: ";

/// How an audit runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AuditMode {
    /// False before any tree exists: a criterion's doubt there means the work was not started, so
    /// no per-criterion question is raised. An inconclusive verdict asks the owner either way.
    pub raise_questions: bool,
    /// The spec file's header declares it implemented (`verdict::declares_implemented`).
    pub declared_implemented: bool,
}

pub async fn audit(
    pool: &SqlitePool,
    spec_id: &str,
    worktree: &Path,
    lineage: &SpecLineage,
    reviewer: &dyn ReviewerRunner,
    verify: &dyn VerifyRunner,
) -> Result<AuditReport, AuditError> {
    let mode = AuditMode {
        raise_questions: true,
        declared_implemented: false,
    };
    audit_with_mode(pool, spec_id, worktree, lineage, reviewer, verify, mode).await
}

/// `audit`, before any tree exists: criteria are reviewed and a Done verdict counts, but a doubt here means the
/// work was not started, so no per-criterion question is raised or settled. An inconclusive verdict
/// still puts its one question to the owner.
pub async fn audit_before_tree(
    pool: &SqlitePool,
    spec_id: &str,
    worktree: &Path,
    lineage: &SpecLineage,
    reviewer: &dyn ReviewerRunner,
    verify: &dyn VerifyRunner,
) -> Result<AuditReport, AuditError> {
    audit_with_mode(
        pool,
        spec_id,
        worktree,
        lineage,
        reviewer,
        verify,
        AuditMode::default(),
    )
    .await
}

/// `audit` or `audit_before_tree` (by `mode.raise_questions`), also told what the spec's header
/// says. A verdict held back by doubt alone is `Inconclusive`: the spec goes to `needs_owner` with
/// one owner question, and no tree is worth opening for it.
pub async fn audit_with_mode(
    pool: &SqlitePool,
    spec_id: &str,
    worktree: &Path,
    lineage: &SpecLineage,
    reviewer: &dyn ReviewerRunner,
    verify: &dyn VerifyRunner,
    mode: AuditMode,
) -> Result<AuditReport, AuditError> {
    let input = reviewer.evidence();
    audit_core(
        pool,
        spec_id,
        worktree,
        lineage,
        reviewer,
        verify,
        mode,
        input.as_ref(),
    )
    .await
}

/// `audit_with_mode`, judging by the evidence the tree's reports cite when `input` is given and
/// they declare any (`evidence.rs`); without either, the whole checkout goes to the reviewer and
/// the verdict is marked `legacy review: `. A spec without criteria is the one legacy case that
/// is not audited at all (`NoCriteria`, no verdict to mark); its tree's report is never refused
/// for a missing `## Evidence` section, since that is only demanded when the tree has criteria.
#[allow(clippy::too_many_arguments)]
async fn audit_core(
    pool: &SqlitePool,
    spec_id: &str,
    worktree: &Path,
    lineage: &SpecLineage,
    reviewer: &dyn ReviewerRunner,
    verify: &dyn VerifyRunner,
    mode: AuditMode,
    input: Option<&EvidenceInput<'_>>,
) -> Result<AuditReport, AuditError> {
    let spec = store::get_spec(pool, spec_id)
        .await?
        .ok_or_else(|| AuditError::NotFound(spec_id.to_owned()))?;
    if matches!(spec.kind, SpecKind::Review | SpecKind::Note) {
        return Err(AuditError::NotASpec(spec.kind));
    }
    let criteria = store::list_criteria(pool, spec_id).await?;
    if criteria.is_empty() {
        return Err(AuditError::NoCriteria);
    }
    if criteria.iter().any(|criterion| {
        criterion.status == CriterionStatus::Stale || criterion.spec_sha != spec.content_sha
    }) {
        return Err(AuditError::StaleCriteria);
    }
    // Verify first: it does not read the reviewer's findings, and a verify that measured nothing
    // (`Unknown`) is not worth a reviewer run, which is the expensive part of the audit. The audit
    // is then held, `last_audited_sha` stays as it was, and a later pass audits it once verify can
    // measure.
    let verify_state = verify.verify(&spec, &criteria).await;
    // A ticket still queued is a capacity wait: nothing is written, so the spec keeps its status and
    // `last_audited_sha`, and the callers hold without counting a retry or asking the owner.
    if verify_state == VerifyState::Queued {
        return Ok(AuditReport {
            reviewer_run_id: String::new(),
            verify: verify_state,
            verdict: Verdict::Inconclusive(vec![NotDoneReason::VerifyNotGreen]),
            status: spec.status,
        });
    }
    if verify_state == VerifyState::Unknown {
        let verdict = Verdict::Inconclusive(vec![NotDoneReason::VerifyNotGreen]);
        let reason = format!("{verdict:?}");
        store::set_status(pool, spec_id, SpecStatus::Audited, Some(&reason)).await?;
        return Ok(AuditReport {
            reviewer_run_id: String::new(),
            verify: verify_state,
            verdict,
            status: SpecStatus::Audited,
        });
    }
    let answers = store::answered_audit_questions(pool, spec_id, DOUBT_QUESTION_PREFIX).await?;
    let by_evidence = input.filter(|input| !evidence::is_legacy(input));
    let decided = match by_evidence {
        Some(input) => {
            evidence::decide(
                pool,
                &spec,
                &criteria,
                worktree,
                lineage,
                reviewer,
                &answers,
                verify_state,
                input,
            )
            .await?
        }
        None => review_all(&spec, &criteria, worktree, lineage, reviewer, &answers).await?,
    };
    let mut doubts = Vec::new();
    for decision in &decided.decisions {
        store::set_criterion_review(
            pool,
            spec_id,
            decision.ordinal,
            decision.status,
            decision.evidence.as_deref(),
            &decision.run_id,
        )
        .await
        .map_err(stale_or_store)?;
        if decision.spend_round {
            store::increment_evidence_rounds(pool, spec_id, decision.ordinal).await?;
        }
        if decision.status != CriterionStatus::Doubt {
            continue;
        }
        if let Some(criterion) = criteria
            .iter()
            .find(|criterion| criterion.ordinal == decision.ordinal)
        {
            doubts.push(format!("{DOUBT_QUESTION_PREFIX}{}", criterion.text));
        }
    }
    if mode.raise_questions {
        store::settle_questions(pool, spec_id, DOUBT_QUESTION_PREFIX, &doubts).await?;
    }
    let reviewed = store::list_criteria(pool, spec_id).await?;
    let existing_evidence = reviewed
        .iter()
        .filter_map(|criterion| criterion.evidence.as_deref())
        .filter(|evidence| evidence_exists(worktree, evidence))
        .map(str::to_owned)
        .collect();
    let facts = ReviewFacts {
        tree_run_ids: lineage.run_ids.clone(),
        tree_lineage_roots: lineage.lineage_roots.clone(),
        reviewers: decided.runs.clone(),
        existing_evidence,
    };
    let verdict = weigh_doubts(
        done(&spec, &reviewed, verify_state, &facts),
        mode.declared_implemented,
    );
    let status = match verdict {
        Verdict::Done => SpecStatus::Done,
        Verdict::Inconclusive(_) => SpecStatus::NeedsOwner,
        Verdict::NotDone(_) => SpecStatus::Audited,
    };
    // One open question while the audit is inconclusive, closed by the first audit that is not.
    let inconclusive = matches!(verdict, Verdict::Inconclusive(_)).then(|| {
        format!(
            "{INCONCLUSIVE_QUESTION_PREFIX}{} ({}). Every unsettled criterion is in doubt, none \
             is a clear miss, so another tree would not settle it. Is the spec done?",
            spec.path, spec.title
        )
    });
    store::settle_questions(
        pool,
        spec_id,
        INCONCLUSIVE_QUESTION_PREFIX,
        inconclusive.as_slice(),
    )
    .await?;
    let legacy = input.is_some() && by_evidence.is_none();
    if legacy {
        tracing::info!(spec = %spec_id, "evidence audit fell back to the legacy review");
    }
    let marker = if legacy { evidence::LEGACY_PREFIX } else { "" };
    // A legacy audit is marked even when it ends `done`, so the owner sees it was not by evidence.
    let reason = (legacy || status != SpecStatus::Done).then(|| format!("{marker}{verdict:?}"));
    store::set_audit_result(pool, spec_id, status, reason.as_deref(), &spec.content_sha)
        .await
        .map_err(stale_or_store)?;
    Ok(AuditReport {
        reviewer_run_id: decided.reviewer_run_id,
        verify: verify_state,
        verdict,
        status,
    })
}

/// The reviewer sees every criterion and the whole checkout (the review before the evidence audit).
async fn review_all(
    spec: &Spec,
    criteria: &[Criterion],
    worktree: &Path,
    lineage: &SpecLineage,
    reviewer: &dyn ReviewerRunner,
    answers: &[Question],
) -> Result<evidence::Decided, AuditError> {
    let answer = reviewer
        .review_with_answers(spec, criteria, answers)
        .await
        .map_err(AuditError::Reviewer)?;
    check_fresh(lineage, criteria, &answer.run)?;
    let decisions = criteria
        .iter()
        .map(|criterion| {
            let review = answer
                .reviews
                .iter()
                .find(|review| review.ordinal == criterion.ordinal);
            let (status, evidence) = judge(worktree, review);
            evidence::Decision {
                ordinal: criterion.ordinal,
                status,
                evidence,
                run_id: answer.run.run_id.clone(),
                spend_round: false,
            }
        })
        .collect();
    Ok(evidence::Decided {
        decisions,
        reviewer_run_id: answer.run.run_id.clone(),
        runs: vec![answer.run],
    })
}

/// A reviewer that already judged this spec, or sits in the tree's lineage, is not independent.
fn check_fresh(
    lineage: &SpecLineage,
    criteria: &[Criterion],
    run: &ReviewerRun,
) -> Result<(), AuditError> {
    let mut forbidden: HashSet<&str> = lineage.run_ids.iter().map(String::as_str).collect();
    forbidden.extend(lineage.lineage_roots.iter().map(String::as_str));
    forbidden.extend(
        criteria
            .iter()
            .filter_map(|criterion| criterion.reviewer_run_id.as_deref()),
    );
    if forbidden.contains(run.run_id.as_str())
        || run
            .lineage_root_id
            .as_deref()
            .is_some_and(|root| forbidden.contains(root))
    {
        return Err(AuditError::ReviewerNotNew {
            run_id: run.run_id.clone(),
        });
    }
    Ok(())
}

/// What one reviewer answer settles for a criterion: met only on a citation that exists, a doubt
/// on a missing answer or a citation that does not exist.
fn judge(worktree: &Path, review: Option<&CriterionReview>) -> (CriterionStatus, Option<String>) {
    let (status, evidence) = match review {
        None => (CriterionStatus::Doubt, None),
        Some(review)
            if review
                .evidence
                .as_deref()
                .is_some_and(|evidence| !evidence_exists(worktree, evidence)) =>
        {
            (CriterionStatus::Doubt, review.evidence.as_deref())
        }
        Some(review) if review.status == CriterionStatus::Met && review.evidence.is_some() => {
            (CriterionStatus::Met, review.evidence.as_deref())
        }
        Some(review) if review.status == CriterionStatus::Unmet => {
            (CriterionStatus::Unmet, review.evidence.as_deref())
        }
        Some(review) => (CriterionStatus::Doubt, review.evidence.as_deref()),
    };
    (status, evidence.map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::spec_backlog::model::{
        Criterion, CriterionKind, CriterionStatus, NewCriterion, Question, Spec, SpecKind,
        SpecStatus,
    };
    use crate::spec_backlog::store;
    use crate::spec_backlog::verdict::{NotDoneReason, ReviewerRun, Verdict, VerifyState};
    use sqlx::SqlitePool;
    use std::collections::BTreeMap;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::SystemTime;

    const SPEC_PATH: &str = "<state_dir>/specs/2026-01-01-alpha.md";
    /// The spec file on disk, relative to the worktree, which doubles as the state dir here.
    const SPEC_FILE: &str = "specs/2026-01-01-alpha.md";
    const SHA: &str = "sha-1";
    const NEW_SHA: &str = "sha-2";
    const LIB_RS: &str = "pub fn first() {}\n\n#[test]\nfn some_test() {}\n";
    const GOOD: &str = "src/lib.rs:1";

    struct FakeReviewer {
        answer: Result<ReviewerAnswer, String>,
        calls: AtomicUsize,
    }

    impl FakeReviewer {
        fn answering(run_id: &str, root: Option<&str>, reviews: Vec<CriterionReview>) -> Self {
            let run = ReviewerRun {
                run_id: run_id.to_owned(),
                lineage_root_id: root.map(str::to_owned),
            };
            Self {
                answer: Ok(ReviewerAnswer { run, reviews }),
                calls: AtomicUsize::new(0),
            }
        }

        fn failing(message: &str) -> Self {
            Self {
                answer: Err(message.to_owned()),
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl ReviewerRunner for FakeReviewer {
        async fn review(
            &self,
            _spec: &Spec,
            _criteria: &[Criterion],
        ) -> Result<ReviewerAnswer, String> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.answer.clone()
        }
    }

    struct FakeVerify {
        state: VerifyState,
        calls: AtomicUsize,
    }

    impl FakeVerify {
        fn new(state: VerifyState) -> Self {
            Self {
                state,
                calls: AtomicUsize::new(0),
            }
        }

        fn calls(&self) -> usize {
            self.calls.load(Ordering::SeqCst)
        }
    }

    #[async_trait::async_trait]
    impl VerifyRunner for FakeVerify {
        async fn verify(&self, _spec: &Spec, _criteria: &[Criterion]) -> VerifyState {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.state
        }
    }

    fn review(ordinal: i64, status: CriterionStatus, evidence: Option<&str>) -> CriterionReview {
        CriterionReview {
            ordinal,
            status,
            evidence: evidence.map(str::to_owned),
        }
    }

    fn met(ordinal: i64, evidence: &str) -> CriterionReview {
        review(ordinal, CriterionStatus::Met, Some(evidence))
    }

    fn populate(root: &Path) {
        fs::create_dir_all(root.join("src")).unwrap();
        fs::write(root.join("src/lib.rs"), LIB_RS).unwrap();
        fs::create_dir_all(root.join("specs")).unwrap();
        fs::write(root.join(SPEC_FILE), "# Alpha\n").unwrap();
    }

    fn worktree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        populate(dir.path());
        dir
    }

    /// Every path under `root` with its bytes (none for a directory) and mtime.
    fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, (Vec<u8>, SystemTime)> {
        let mut seen = BTreeMap::new();
        let mut pending = vec![root.to_path_buf()];
        while let Some(path) = pending.pop() {
            let meta = fs::metadata(&path).unwrap();
            let modified = meta.modified().unwrap();
            let bytes = if meta.is_dir() {
                for entry in fs::read_dir(&path).unwrap() {
                    pending.push(entry.unwrap().path());
                }
                Vec::new()
            } else {
                fs::read(&path).unwrap()
            };
            seen.insert(path, (bytes, modified));
        }
        seen
    }

    async fn exec(pool: &SqlitePool, sql: &'static str, binds: &[&str]) {
        let mut query = sqlx::query(sql);
        for value in binds {
            query = query.bind((*value).to_owned());
        }
        query.execute(pool).await.unwrap();
    }

    fn open_items(texts: &[&str]) -> Vec<NewCriterion> {
        texts
            .iter()
            .map(|text| NewCriterion {
                text: (*text).to_owned(),
                kind: CriterionKind::Behavior,
                verify_hint: None,
                status: CriterionStatus::Open,
            })
            .collect()
    }

    struct Fixture {
        pool: SqlitePool,
        worktree: tempfile::TempDir,
        id: String,
    }

    impl Fixture {
        /// A registered spec of kind `spec`, status `extracted`, with one open criterion per text.
        async fn new(texts: &[&str]) -> Self {
            let pool = crate::testdb::fresh_pool().await;
            let spec = store::upsert_by_path(&pool, None, SPEC_PATH, "Title", SHA)
                .await
                .unwrap();
            store::replace_criteria(&pool, &spec.id, SHA, &open_items(texts))
                .await
                .unwrap();
            exec(
                &pool,
                "UPDATE specs SET kind = 'spec', status = 'extracted' WHERE id = ?",
                &[spec.id.as_str()],
            )
            .await;
            Self {
                pool,
                worktree: worktree(),
                id: spec.id,
            }
        }

        async fn run(
            &self,
            reviewer: &FakeReviewer,
            verify: &FakeVerify,
        ) -> Result<AuditReport, AuditError> {
            self.run_in(&SpecLineage::default(), reviewer, verify).await
        }

        async fn run_in(
            &self,
            lineage: &SpecLineage,
            reviewer: &FakeReviewer,
            verify: &FakeVerify,
        ) -> Result<AuditReport, AuditError> {
            audit(
                &self.pool,
                &self.id,
                self.worktree.path(),
                lineage,
                reviewer,
                verify,
            )
            .await
        }

        async fn run_before_tree(
            &self,
            reviewer: &FakeReviewer,
            verify: &FakeVerify,
        ) -> Result<AuditReport, AuditError> {
            audit_before_tree(
                &self.pool,
                &self.id,
                self.worktree.path(),
                &SpecLineage::default(),
                reviewer,
                verify,
            )
            .await
        }

        async fn spec(&self) -> Spec {
            store::get_spec(&self.pool, &self.id)
                .await
                .unwrap()
                .unwrap()
        }

        async fn criteria(&self) -> Vec<Criterion> {
            store::list_criteria(&self.pool, &self.id).await.unwrap()
        }

        async fn questions(&self) -> Vec<Question> {
            store::list_questions(&self.pool, &self.id).await.unwrap()
        }

        /// All the audit may write, to compare before and after a refusal.
        async fn state(&self) -> (Spec, Vec<Criterion>, Vec<Question>) {
            (
                self.spec().await,
                self.criteria().await,
                self.questions().await,
            )
        }

        async fn has_open_question_about(&self, text: &str) -> bool {
            self.questions()
                .await
                .iter()
                .any(|q| q.status == "open" && q.question.contains(text))
        }
    }

    fn reasons(verdict: &Verdict) -> &[NotDoneReason] {
        match verdict {
            Verdict::NotDone(reasons) => reasons,
            Verdict::Done => panic!("expected NotDone, got Done"),
            Verdict::Inconclusive(reasons) => {
                panic!("expected NotDone, got Inconclusive({reasons:?})")
            }
        }
    }

    async fn run_with_mode(
        fx: &Fixture,
        reviewer: &FakeReviewer,
        verify: &FakeVerify,
        mode: AuditMode,
    ) -> Result<AuditReport, AuditError> {
        audit_with_mode(
            &fx.pool,
            &fx.id,
            fx.worktree.path(),
            &SpecLineage::default(),
            reviewer,
            verify,
            mode,
        )
        .await
    }

    fn open_inconclusive_questions(questions: &[Question]) -> usize {
        questions
            .iter()
            .filter(|q| q.status == "open" && q.question.starts_with(INCONCLUSIVE_QUESTION_PREFIX))
            .count()
    }

    /// The foundation-spec audit: every criterion in doubt, verify not green. Before any
    /// tree that is inconclusive, never NotDone: the spec goes to the owner with one question.
    #[tokio::test]
    async fn only_doubts_and_verify_not_green_go_to_the_owner() {
        let fx = Fixture::new(&["the widget renders", "the widget resizes"]).await;
        let reviewer = FakeReviewer::answering(
            "review-1",
            None,
            vec![
                review(1, CriterionStatus::Doubt, Some(GOOD)),
                review(2, CriterionStatus::Doubt, None),
            ],
        );
        let verify = FakeVerify::new(VerifyState::Red);

        let report = fx.run_before_tree(&reviewer, &verify).await.unwrap();

        let Verdict::Inconclusive(reasons) = &report.verdict else {
            panic!("expected Inconclusive, got {:?}", report.verdict);
        };
        assert!(
            reasons.contains(&NotDoneReason::VerifyNotGreen),
            "{reasons:?}"
        );
        assert!(
            !reasons.contains(&NotDoneReason::DeclaredImplemented),
            "{reasons:?}"
        );
        assert_eq!(report.status, SpecStatus::NeedsOwner);
        let spec = fx.spec().await;
        assert_eq!(spec.status, SpecStatus::NeedsOwner);
        assert!(
            spec.status_reason
                .as_deref()
                .is_some_and(|r| r.starts_with("Inconclusive")),
            "{:?}",
            spec.status_reason
        );
        let questions = fx.questions().await;
        // One spec-level question, and none per criterion before a tree.
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert_eq!(open_inconclusive_questions(&questions), 1);

        // Asked once across audits, and closed by the first audit that is not inconclusive.
        let again = FakeReviewer::answering(
            "review-2",
            None,
            vec![
                review(1, CriterionStatus::Doubt, Some(GOOD)),
                review(2, CriterionStatus::Doubt, None),
            ],
        );
        fx.run_before_tree(&again, &verify).await.unwrap();
        assert_eq!(open_inconclusive_questions(&fx.questions().await), 1);
        let done = FakeReviewer::answering("review-3", None, vec![met(1, GOOD), met(2, GOOD)]);
        let green = FakeVerify::new(VerifyState::Green);
        let report = fx.run_before_tree(&done, &green).await.unwrap();
        assert_eq!(report.verdict, Verdict::Done);
        assert_eq!(open_inconclusive_questions(&fx.questions().await), 0);
    }

    /// A verify that measured nothing is not an owner matter: the audit stays inconclusive, but the
    /// spec is not parked with the owner, no question is raised, and `last_audited_sha` is not set
    /// so the next pass audits again. The reviewer is not run at all.
    #[tokio::test]
    async fn doubts_with_an_unmeasured_verify_do_not_go_to_the_owner() {
        let fx = Fixture::new(&["the widget renders"]).await;
        let reviewer = FakeReviewer::answering(
            "review-1",
            None,
            vec![review(1, CriterionStatus::Doubt, None)],
        );
        let verify = FakeVerify::new(VerifyState::Unknown);

        let report = fx.run_before_tree(&reviewer, &verify).await.unwrap();

        assert!(matches!(report.verdict, Verdict::Inconclusive(_)));
        assert_eq!(report.verify, VerifyState::Unknown);
        assert_eq!(report.status, SpecStatus::Audited);
        let spec = fx.spec().await;
        assert_eq!(spec.status, SpecStatus::Audited);
        assert_eq!(spec.last_audited_sha, None);
        assert_eq!(open_inconclusive_questions(&fx.questions().await), 0);
        assert_eq!(
            reviewer.calls(),
            0,
            "no reviewer run for an unmeasured verify"
        );
        assert_eq!(verify.calls(), 1);
        assert!(report.reviewer_run_id.is_empty());
    }

    /// A queued verify writes nothing: no `Audited` status, no inconclusive reason, no reviewer run.
    #[tokio::test]
    async fn a_queued_verify_holds_the_audit_without_a_verdict_on_the_spec() {
        let fx = Fixture::new(&["the widget renders"]).await;
        let reviewer = FakeReviewer::answering("review-1", None, vec![met(1, GOOD)]);
        let before = fx.spec().await.status;

        let report = fx
            .run_before_tree(&reviewer, &FakeVerify::new(VerifyState::Queued))
            .await
            .unwrap();

        assert_eq!(report.verify, VerifyState::Queued);
        assert_eq!(reviewer.calls(), 0);
        let spec = fx.spec().await;
        assert_eq!(spec.status, before);
        assert_eq!(spec.last_audited_sha, None);
        assert_eq!(open_inconclusive_questions(&fx.questions().await), 0);
    }

    /// Once verify measures, the same spec gets its reviewer run and a real verdict.
    #[tokio::test]
    async fn an_audit_held_for_an_unmeasured_verify_runs_the_reviewer_once_verify_measures() {
        let fx = Fixture::new(&["the widget renders"]).await;
        let reviewer = FakeReviewer::answering("review-1", None, vec![met(1, GOOD)]);

        fx.run_before_tree(&reviewer, &FakeVerify::new(VerifyState::Unknown))
            .await
            .unwrap();
        assert_eq!(reviewer.calls(), 0);

        let report = fx
            .run_before_tree(&reviewer, &FakeVerify::new(VerifyState::Green))
            .await
            .unwrap();

        assert_eq!(reviewer.calls(), 1);
        assert_eq!(report.verdict, Verdict::Done);
        assert_eq!(fx.spec().await.last_audited_sha.as_deref(), Some(SHA));
    }

    #[tokio::test]
    async fn a_clear_miss_beside_doubts_stays_not_done() {
        let fx = Fixture::new(&["the widget renders", "the widget resizes"]).await;
        let reviewer = FakeReviewer::answering(
            "review-1",
            None,
            vec![
                review(1, CriterionStatus::Doubt, None),
                review(2, CriterionStatus::Unmet, None),
            ],
        );
        let verify = FakeVerify::new(VerifyState::Red);

        let report = fx.run_before_tree(&reviewer, &verify).await.unwrap();

        assert!(
            matches!(report.verdict, Verdict::NotDone(_)),
            "{:?}",
            report.verdict
        );
        assert_eq!(report.status, SpecStatus::Audited);
        assert_eq!(open_inconclusive_questions(&fx.questions().await), 0);
    }

    /// A header saying `Estado: implementado` weighs green doubts toward inconclusive too, and the
    /// verdict says why.
    #[tokio::test]
    async fn a_header_declaring_it_implemented_makes_green_doubts_inconclusive() {
        let fx = Fixture::new(&["the widget renders"]).await;
        let reviewer = FakeReviewer::answering(
            "review-1",
            None,
            vec![review(1, CriterionStatus::Doubt, None)],
        );
        let verify = FakeVerify::new(VerifyState::Green);
        let mode = AuditMode {
            raise_questions: false,
            declared_implemented: true,
        };

        let report = run_with_mode(&fx, &reviewer, &verify, mode).await.unwrap();

        assert_eq!(
            report.verdict,
            Verdict::Inconclusive(vec![
                NotDoneReason::Unresolved {
                    ordinal: 1,
                    status: CriterionStatus::Doubt,
                },
                NotDoneReason::DeclaredImplemented,
            ])
        );
        assert_eq!(fx.spec().await.status, SpecStatus::NeedsOwner);
        assert_eq!(open_inconclusive_questions(&fx.questions().await), 1);
    }

    fn has_reason_text(spec: &Spec) -> bool {
        spec.status_reason
            .as_deref()
            .is_some_and(|reason| !reason.trim().is_empty())
    }

    #[tokio::test]
    async fn marks_criterion_met_only_with_evidence() {
        let fx = Fixture::new(&["the widget renders"]).await;
        let reviewer = FakeReviewer::answering("review-1", None, vec![met(1, GOOD)]);
        let verify = FakeVerify::new(VerifyState::Green);

        fx.run(&reviewer, &verify).await.unwrap();

        let criteria = fx.criteria().await;
        assert_eq!(criteria.len(), 1);
        assert_eq!(criteria[0].status, CriterionStatus::Met);
        assert_eq!(criteria[0].evidence.as_deref(), Some(GOOD));
        assert_eq!(criteria[0].reviewer_run_id.as_deref(), Some("review-1"));
        assert!(criteria[0].checked_at.is_some());
        assert!(fx.questions().await.is_empty());
    }

    #[tokio::test]
    async fn criterion_without_evidence_becomes_doubt() {
        let text = "the widget renders";
        let fx = Fixture::new(&[text]).await;
        let reviewer = FakeReviewer::answering(
            "review-1",
            None,
            vec![review(1, CriterionStatus::Met, None)],
        );
        let verify = FakeVerify::new(VerifyState::Green);

        let report = fx.run(&reviewer, &verify).await.unwrap();

        let criteria = fx.criteria().await;
        assert_eq!(criteria[0].status, CriterionStatus::Doubt);
        assert_eq!(criteria[0].evidence, None);
        assert_eq!(report.status, SpecStatus::Audited);
        assert!(
            reasons(&report.verdict).contains(&NotDoneReason::Unresolved {
                ordinal: 1,
                status: CriterionStatus::Doubt,
            })
        );
        let spec = fx.spec().await;
        assert_eq!(spec.status, SpecStatus::Audited);
        assert!(has_reason_text(&spec), "{:?}", spec.status_reason);
        assert_eq!(spec.last_audited_sha.as_deref(), Some(SHA));
        assert!(fx.has_open_question_about(text).await);
    }

    #[tokio::test]
    async fn audit_before_tree_raises_no_question_for_a_doubt() {
        let fx = Fixture::new(&["the widget renders"]).await;
        let reviewer = FakeReviewer::answering(
            "review-1",
            None,
            vec![review(1, CriterionStatus::Doubt, Some(GOOD))],
        );
        let verify = FakeVerify::new(VerifyState::Green);

        fx.run_before_tree(&reviewer, &verify).await.unwrap();

        assert_eq!(fx.criteria().await[0].status, CriterionStatus::Doubt);
        assert!(fx.questions().await.is_empty());
    }

    #[tokio::test]
    async fn audit_after_a_tree_still_raises_the_question_for_a_doubt() {
        let text = "the widget renders";
        let fx = Fixture::new(&[text]).await;
        let reviewer = FakeReviewer::answering(
            "review-1",
            None,
            vec![review(1, CriterionStatus::Doubt, Some(GOOD))],
        );
        let verify = FakeVerify::new(VerifyState::Green);

        fx.run(&reviewer, &verify).await.unwrap();

        assert_eq!(fx.questions().await.len(), 1);
        assert!(fx.has_open_question_about(text).await);
    }

    #[tokio::test]
    async fn citation_of_a_missing_file_or_line_becomes_doubt() {
        let (first, second) = ("the widget renders", "the widget resizes");
        let fx = Fixture::new(&[first, second]).await;
        let (absent_file, absent_line) = ("src/absent.rs:1", "src/lib.rs:9999");
        let reviewer = FakeReviewer::answering(
            "review-1",
            None,
            vec![met(1, absent_file), met(2, absent_line)],
        );
        let verify = FakeVerify::new(VerifyState::Green);

        let report = fx.run(&reviewer, &verify).await.unwrap();

        let criteria = fx.criteria().await;
        assert_eq!(criteria[0].status, CriterionStatus::Doubt);
        assert_eq!(criteria[0].evidence.as_deref(), Some(absent_file));
        assert_eq!(criteria[1].status, CriterionStatus::Doubt);
        assert_eq!(criteria[1].evidence.as_deref(), Some(absent_line));
        assert!(matches!(report.verdict, Verdict::NotDone(_)));
        assert_ne!(report.status, SpecStatus::Done);
        assert_ne!(fx.spec().await.status, SpecStatus::Done);
        assert!(fx.has_open_question_about(first).await);
        assert!(fx.has_open_question_about(second).await);
    }

    #[tokio::test]
    async fn criterion_left_unreviewed_becomes_doubt() {
        let texts = [
            "reviewed and met",
            "never reviewed",
            "reviewed and unmet",
            "reviewed as open",
            "reviewed as stale",
        ];
        let fx = Fixture::new(&texts).await;
        let reviewer = FakeReviewer::answering(
            "review-1",
            None,
            vec![
                met(1, GOOD),
                review(3, CriterionStatus::Unmet, None),
                review(4, CriterionStatus::Open, None),
                review(5, CriterionStatus::Stale, None),
                met(99, GOOD),
            ],
        );
        let verify = FakeVerify::new(VerifyState::Green);

        fx.run(&reviewer, &verify).await.unwrap();

        let criteria = fx.criteria().await;
        let stored: Vec<(i64, CriterionStatus)> =
            criteria.iter().map(|c| (c.ordinal, c.status)).collect();
        assert_eq!(
            stored,
            vec![
                (1, CriterionStatus::Met),
                (2, CriterionStatus::Doubt),
                (3, CriterionStatus::Unmet),
                (4, CriterionStatus::Doubt),
                (5, CriterionStatus::Doubt),
            ],
            "ordinal 99 must create no row"
        );
        for criterion in &criteria {
            assert_eq!(criterion.reviewer_run_id.as_deref(), Some("review-1"));
            assert!(criterion.checked_at.is_some());
        }
        // One question per doubt: an unmet criterion asks the owner nothing.
        assert_eq!(fx.questions().await.len(), 3);
        for text in [texts[1], texts[3], texts[4]] {
            assert!(fx.has_open_question_about(text).await, "{text}");
        }
    }

    #[tokio::test]
    async fn reviewer_run_must_be_new() {
        let fx = Fixture::new(&["the widget renders", "the widget resizes"]).await;
        let lineage = SpecLineage {
            run_ids: vec!["tree-run".to_owned()],
            lineage_roots: vec!["tree-root".to_owned()],
        };
        let reviews = || vec![met(1, GOOD), met(2, GOOD)];

        let refused = |run_id: &'static str, root: Option<&'static str>| {
            (
                run_id,
                root,
                FakeReviewer::answering(run_id, root, reviews()),
            )
        };
        let in_lineage = [
            refused("tree-run", None),
            refused("tree-root", None),
            refused("fresh", Some("tree-run")),
            refused("fresh", Some("tree-root")),
        ];
        for (run_id, root, reviewer) in &in_lineage {
            let before = fx.state().await;
            let verify = FakeVerify::new(VerifyState::Green);
            let result = fx.run_in(&lineage, reviewer, &verify).await;
            let case = format!("{run_id} / {root:?}");
            assert!(
                matches!(result, Err(AuditError::ReviewerNotNew { .. })),
                "{case}: {result:?}"
            );
            assert_eq!(verify.calls(), 1, "{case}");
            assert_eq!(reviewer.calls(), 1, "{case}");
            assert_eq!(fx.state().await, before, "{case}");
        }

        // A run that already reviewed this spec, in another audit, is not new either.
        exec(
            &fx.pool,
            "UPDATE spec_criteria SET reviewer_run_id = 'old-review' \
             WHERE spec_id = ? AND ordinal = 2",
            &[fx.id.as_str()],
        )
        .await;
        let already_reviewed = [
            refused("old-review", None),
            refused("fresh", Some("old-review")),
        ];
        for (run_id, root, reviewer) in &already_reviewed {
            let before = fx.state().await;
            let verify = FakeVerify::new(VerifyState::Green);
            let result = fx.run_in(&lineage, reviewer, &verify).await;
            let case = format!("{run_id} / {root:?}");
            assert!(
                matches!(result, Err(AuditError::ReviewerNotNew { .. })),
                "{case}: {result:?}"
            );
            assert_eq!(verify.calls(), 1, "{case}");
            assert_eq!(fx.state().await, before, "{case}");
        }

        let reviewer = FakeReviewer::answering("fresh", Some("unrelated-root"), reviews());
        let verify = FakeVerify::new(VerifyState::Green);
        let report = fx.run_in(&lineage, &reviewer, &verify).await.unwrap();
        assert_eq!(report.reviewer_run_id, "fresh");
        assert_eq!(report.verdict, Verdict::Done);
        assert_eq!(verify.calls(), 1);
        for criterion in fx.criteria().await {
            assert_eq!(criterion.reviewer_run_id.as_deref(), Some("fresh"));
        }
    }

    #[tokio::test]
    async fn verify_red_keeps_spec_not_done() {
        {
            let state = VerifyState::Red;
            let fx = Fixture::new(&["the widget renders"]).await;
            let reviewer = FakeReviewer::answering("review-1", None, vec![met(1, GOOD)]);
            let verify = FakeVerify::new(state);

            let report = fx.run(&reviewer, &verify).await.unwrap();

            assert_eq!(report.verify, state);
            assert!(
                reasons(&report.verdict).contains(&NotDoneReason::VerifyNotGreen),
                "{state:?}"
            );
            assert_eq!(report.status, SpecStatus::Audited, "{state:?}");
            let spec = fx.spec().await;
            assert_eq!(spec.status, SpecStatus::Audited, "{state:?}");
            assert!(has_reason_text(&spec), "{state:?}");
            assert_eq!(spec.last_audited_sha.as_deref(), Some(SHA), "{state:?}");
            assert_eq!(fx.criteria().await[0].status, CriterionStatus::Met);
        }
    }

    #[tokio::test]
    async fn all_met_and_green_marks_spec_done() {
        let fx = Fixture::new(&["the widget renders", "the widget resizes"]).await;
        let lineage = SpecLineage {
            run_ids: vec!["tree-run".to_owned()],
            lineage_roots: vec!["tree-root".to_owned()],
        };
        let reviewer = FakeReviewer::answering(
            "review-1",
            Some("review-root"),
            vec![met(1, GOOD), met(2, "src/lib.rs#some_test")],
        );
        let verify = FakeVerify::new(VerifyState::Green);

        let report = fx.run_in(&lineage, &reviewer, &verify).await.unwrap();

        assert_eq!(report.reviewer_run_id, "review-1");
        assert_eq!(report.verify, VerifyState::Green);
        assert_eq!(report.verdict, Verdict::Done);
        assert_eq!(report.status, SpecStatus::Done);
        assert_eq!(reviewer.calls(), 1);
        assert_eq!(verify.calls(), 1);
        let spec = fx.spec().await;
        assert_eq!(spec.status, SpecStatus::Done);
        assert_eq!(
            spec.last_audited_sha.as_deref(),
            Some(spec.content_sha.as_str())
        );
        assert!(fx.questions().await.is_empty());
    }

    #[tokio::test]
    async fn doubt_is_never_done() {
        let doubted = "the widget resizes";
        let fx = Fixture::new(&["the widget renders", doubted, "the widget closes"]).await;
        // The doubt carries a citation that exists: a reviewer's doubt still stands.
        let reviewer = FakeReviewer::answering(
            "review-1",
            None,
            vec![
                met(1, GOOD),
                review(2, CriterionStatus::Doubt, Some(GOOD)),
                met(3, GOOD),
            ],
        );
        let verify = FakeVerify::new(VerifyState::Green);

        let report = fx.run(&reviewer, &verify).await.unwrap();

        assert_eq!(fx.criteria().await[1].status, CriterionStatus::Doubt);
        assert!(
            reasons(&report.verdict).contains(&NotDoneReason::Unresolved {
                ordinal: 2,
                status: CriterionStatus::Doubt,
            })
        );
        assert_ne!(report.status, SpecStatus::Done);
        assert_ne!(fx.spec().await.status, SpecStatus::Done);
        assert_eq!(fx.questions().await.len(), 1);
        assert!(fx.has_open_question_about(doubted).await);
    }

    #[tokio::test]
    async fn a_repeated_doubt_asks_the_owner_once() {
        let text = "the widget renders";
        let fx = Fixture::new(&[text]).await;
        let first = FakeReviewer::answering(
            "review-1",
            None,
            vec![review(1, CriterionStatus::Doubt, None)],
        );
        let second = FakeReviewer::answering(
            "review-2",
            None,
            vec![review(1, CriterionStatus::Doubt, None)],
        );
        let verify = FakeVerify::new(VerifyState::Green);

        fx.run(&first, &verify).await.unwrap();
        fx.run(&second, &verify).await.unwrap();

        let open: Vec<_> = fx
            .questions()
            .await
            .into_iter()
            .filter(|question| question.status == "open")
            .collect();
        assert_eq!(open.len(), 1);
        assert!(open[0].question.contains(text));
    }

    #[tokio::test]
    async fn a_doubt_met_later_closes_its_question() {
        let fx = Fixture::new(&["the widget renders"]).await;
        let doubt = FakeReviewer::answering(
            "review-1",
            None,
            vec![review(1, CriterionStatus::Doubt, None)],
        );
        let met_later = FakeReviewer::answering("review-2", None, vec![met(1, GOOD)]);
        let verify = FakeVerify::new(VerifyState::Green);

        fx.run(&doubt, &verify).await.unwrap();
        fx.run(&met_later, &verify).await.unwrap();

        assert!(
            fx.questions()
                .await
                .iter()
                .all(|question| question.status != "open")
        );
    }

    #[tokio::test]
    async fn an_answered_question_stays_answered_after_a_later_audit() {
        let fx = Fixture::new(&["the widget renders"]).await;
        let doubt = FakeReviewer::answering(
            "review-1",
            None,
            vec![review(1, CriterionStatus::Doubt, None)],
        );
        let met_later = FakeReviewer::answering("review-2", None, vec![met(1, GOOD)]);
        let verify = FakeVerify::new(VerifyState::Green);

        fx.run(&doubt, &verify).await.unwrap();
        let question = fx.questions().await.into_iter().next().unwrap();
        store::answer_question(&fx.pool, &question.id, "Use the default port")
            .await
            .unwrap();
        fx.run(&met_later, &verify).await.unwrap();

        // This guard passes today: a later audit must not reopen an answered question.
        let questions = fx.questions().await;
        assert_eq!(questions.len(), 1);
        assert_eq!(questions[0].status, "answered");
        assert_eq!(questions[0].answer.as_deref(), Some("Use the default port"));
    }

    #[tokio::test]
    async fn answered_doubt_remains_unfinished_without_reasking() {
        let fx = Fixture::new(&["the widget renders"]).await;
        let first = FakeReviewer::answering(
            "review-1",
            None,
            vec![review(1, CriterionStatus::Doubt, None)],
        );
        let second = FakeReviewer::answering(
            "review-2",
            None,
            vec![review(1, CriterionStatus::Doubt, None)],
        );
        let verify = FakeVerify::new(VerifyState::Green);

        fx.run(&first, &verify).await.unwrap();
        let question = fx.questions().await.into_iter().next().unwrap();
        store::answer_question(&fx.pool, &question.id, "Use the default port")
            .await
            .unwrap();
        let report = fx.run(&second, &verify).await.unwrap();

        // The reviewer still doubts, so the spec is not finished, but the owner is not asked again
        // and the answered row is kept as it was.
        assert_ne!(report.status, SpecStatus::Done);
        assert_ne!(fx.spec().await.status, SpecStatus::Done);
        let questions = fx.questions().await;
        assert_eq!(questions.len(), 1, "{questions:?}");
        assert_eq!(questions[0].id, question.id);
        assert_eq!(questions[0].status, "answered");
        assert_eq!(questions[0].answer.as_deref(), Some("Use the default port"));
        assert!(!fx.has_open_question_about("the widget renders").await);
    }

    #[tokio::test]
    async fn audit_writes_nothing_to_the_checkout() {
        let fx = Fixture::new(&["the widget renders"]).await;
        let root = fx.worktree.path();
        let before = snapshot_tree(root);
        assert!(before.contains_key(&root.join(SPEC_FILE)));
        assert!(before.contains_key(&root.join("src/lib.rs")));
        let reviewer = FakeReviewer::answering("review-1", None, vec![met(1, GOOD)]);
        let verify = FakeVerify::new(VerifyState::Green);

        let report = fx.run(&reviewer, &verify).await.unwrap();

        assert_eq!(report.status, SpecStatus::Done);
        assert_eq!(snapshot_tree(root), before);
        assert_eq!(fx.spec().await.tree_id, None);

        // The source half: production code cannot open a file for writing nor start a tree.
        let production = include_str!("audit.rs")
            .split("mod tests {")
            .next()
            .unwrap();
        for forbidden in [
            "OpenOptions",
            "File::create",
            "fs::write",
            "create_dir",
            "remove_file",
            "tree_job::",
            "create_run",
        ] {
            assert!(!production.contains(forbidden), "{forbidden}");
        }
        assert!(production.contains("evidence_exists"));
    }

    #[tokio::test]
    async fn review_and_note_kinds_are_refused() {
        for kind in [SpecKind::Review, SpecKind::Note] {
            let fx = Fixture::new(&["the widget renders"]).await;
            exec(
                &fx.pool,
                "UPDATE specs SET kind = ? WHERE id = ?",
                &[kind.as_str(), fx.id.as_str()],
            )
            .await;
            let before = fx.state().await;
            let reviewer = FakeReviewer::answering("review-1", None, vec![met(1, GOOD)]);
            let verify = FakeVerify::new(VerifyState::Green);

            let result = fx.run(&reviewer, &verify).await;

            assert!(
                matches!(result, Err(AuditError::NotASpec(refused)) if refused == kind),
                "{kind:?}: {result:?}"
            );
            assert_eq!(reviewer.calls(), 0, "{kind:?}");
            assert_eq!(verify.calls(), 0, "{kind:?}");
            assert_eq!(fx.state().await, before, "{kind:?}");
        }
    }

    #[tokio::test]
    async fn no_criteria_is_refused_without_a_run() {
        let fx = Fixture::new(&[]).await;
        let before = fx.state().await;
        let reviewer = FakeReviewer::answering("review-1", None, Vec::new());
        let verify = FakeVerify::new(VerifyState::Green);

        let result = fx.run(&reviewer, &verify).await;

        assert!(matches!(result, Err(AuditError::NoCriteria)), "{result:?}");
        assert_eq!(reviewer.calls(), 0);
        assert_eq!(verify.calls(), 0);
        assert_eq!(fx.state().await, before);
    }

    #[tokio::test]
    async fn stale_criteria_are_refused_without_a_run() {
        let texts = ["the widget renders", "the widget resizes"];
        let fx = Fixture::new(&texts).await;
        store::upsert_by_path(&fx.pool, None, SPEC_PATH, "Title", NEW_SHA)
            .await
            .unwrap();

        async fn assert_refused(fx: &Fixture, case: &str) {
            let before = fx.state().await;
            let reviewer =
                FakeReviewer::answering("review-1", None, vec![met(1, GOOD), met(2, GOOD)]);
            let verify = FakeVerify::new(VerifyState::Green);
            let result = fx.run(&reviewer, &verify).await;
            assert!(
                matches!(result, Err(AuditError::StaleCriteria)),
                "{case}: {result:?}"
            );
            assert_eq!(reviewer.calls(), 0, "{case}");
            assert_eq!(verify.calls(), 0, "{case}");
            assert_eq!(fx.state().await, before, "{case}");
        }

        assert_refused(&fx, "marked stale by the upsert").await;

        // An old `spec_sha` alone is enough, whatever the status says.
        exec(
            &fx.pool,
            "UPDATE spec_criteria SET status = 'open' WHERE spec_id = ?",
            &[fx.id.as_str()],
        )
        .await;
        assert_refused(&fx, "old spec_sha, status open").await;

        // And one stale criterion among current ones.
        store::replace_criteria(&fx.pool, &fx.id, NEW_SHA, &open_items(&texts))
            .await
            .unwrap();
        exec(
            &fx.pool,
            "UPDATE spec_criteria SET status = 'stale' WHERE spec_id = ? AND ordinal = 2",
            &[fx.id.as_str()],
        )
        .await;
        assert_refused(&fx, "current spec_sha, one status stale").await;
    }

    #[tokio::test]
    async fn an_audit_overtaken_by_an_edit_does_not_mark_the_spec_done() {
        struct EditingReviewer {
            pool: SqlitePool,
            id: String,
        }

        #[async_trait::async_trait]
        impl ReviewerRunner for EditingReviewer {
            async fn review(
                &self,
                _spec: &Spec,
                criteria: &[Criterion],
            ) -> Result<ReviewerAnswer, String> {
                store::upsert_by_path(&self.pool, None, SPEC_PATH, "Title", NEW_SHA)
                    .await
                    .map_err(|error| error.to_string())?;
                Ok(ReviewerAnswer {
                    run: ReviewerRun {
                        run_id: "review-1".to_owned(),
                        lineage_root_id: None,
                    },
                    reviews: criteria
                        .iter()
                        .map(|criterion| met(criterion.ordinal, GOOD))
                        .collect(),
                })
            }
        }

        let fx = Fixture::new(&["one", "two"]).await;
        let reviewer = EditingReviewer {
            pool: fx.pool.clone(),
            id: fx.id.clone(),
        };
        let verify = FakeVerify::new(VerifyState::Green);

        let result = audit(
            &fx.pool,
            &reviewer.id,
            fx.worktree.path(),
            &SpecLineage::default(),
            &reviewer,
            &verify,
        )
        .await;

        assert!(
            matches!(result, Err(AuditError::StaleCriteria)),
            "{result:?}"
        );
        let spec = fx.spec().await;
        assert_eq!(spec.status, SpecStatus::Discovered);
        assert_eq!(spec.content_sha, NEW_SHA);
        assert!(
            fx.criteria()
                .await
                .iter()
                .all(|criterion| criterion.status == CriterionStatus::Stale)
        );
        assert!(
            fx.criteria()
                .await
                .iter()
                .all(|criterion| criterion.status != CriterionStatus::Met)
        );
    }

    #[tokio::test]
    async fn reviewer_failure_changes_nothing() {
        let fx = Fixture::new(&["the widget renders"]).await;
        let before = fx.state().await;
        let reviewer = FakeReviewer::failing("the run crashed");
        let verify = FakeVerify::new(VerifyState::Green);

        let result = fx.run(&reviewer, &verify).await;

        assert!(matches!(result, Err(AuditError::Reviewer(_))), "{result:?}");
        assert_eq!(reviewer.calls(), 1);
        assert_eq!(verify.calls(), 1);
        assert_eq!(fx.state().await, before);
    }

    #[tokio::test]
    async fn unknown_spec_is_not_found() {
        let pool = crate::testdb::fresh_pool().await;
        let dir = worktree();
        let reviewer = FakeReviewer::answering("review-1", None, Vec::new());
        let verify = FakeVerify::new(VerifyState::Green);

        let result = audit(
            &pool,
            "no-such-spec",
            dir.path(),
            &SpecLineage::default(),
            &reviewer,
            &verify,
        )
        .await;

        assert!(matches!(result, Err(AuditError::NotFound(_))), "{result:?}");
        assert_eq!(reviewer.calls(), 0);
        assert_eq!(verify.calls(), 0);
    }

    #[test]
    fn evidence_exists_checks_file_and_line() {
        let dir = worktree();
        let root = dir.path();
        let last = LIB_RS.lines().count();

        for good in [
            "src/lib.rs:1".to_owned(),
            format!("src/lib.rs:{last}"),
            "src/lib.rs#some_test".to_owned(),
        ] {
            assert!(evidence_exists(root, &good), "{good:?}");
        }
        for bad in [
            String::new(),
            "   ".to_owned(),
            "src/lib.rs".to_owned(),
            "src/lib.rs:0".to_owned(),
            format!("src/lib.rs:{}", last + 1),
            "src/lib.rs:9999".to_owned(),
            "src/lib.rs:abc".to_owned(),
            "src/absent.rs:1".to_owned(),
            "src/lib.rs#absent_fn".to_owned(),
            "src/lib.rs#".to_owned(),
            "some_test".to_owned(),
            "src:1".to_owned(),
        ] {
            assert!(!evidence_exists(root, &bad), "{bad:?}");
        }
    }

    #[test]
    fn evidence_cannot_escape_the_worktree() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.rs");
        fs::write(&outside, "fn outside_fn() {}\n").unwrap();
        let root = dir.path().join("worktree");
        populate(&root);
        let absolute_outside = outside.display();
        let absolute_inside = root.join("src/lib.rs");
        let absolute_inside = absolute_inside.display();

        for bad in [
            "../outside.rs:1".to_owned(),
            "../outside.rs#outside_fn".to_owned(),
            "src/../src/lib.rs:1".to_owned(),
            format!("{absolute_outside}:1"),
            format!("{absolute_outside}#outside_fn"),
            format!("{absolute_inside}:1"),
        ] {
            assert!(!evidence_exists(&root, &bad), "{bad:?}");
        }
        // The worktree itself still resolves, so the refusals above are about the path.
        assert!(evidence_exists(&root, GOOD));
    }
}
