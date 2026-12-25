//! Two triage rules for spec questions that were never real questions.
//!
//! - `rule:extractor_error` closes an open question whose text starts with `Extraction needs owner
//!   input:` (an extractor failure that reached the owner) with reason `not_a_question`.
//! - `rule:inherited_point` closes an open question that points at an inherited / left-open item, and
//!   only with mechanical proof: the question text carries a marker AND the section it cites (`§N` in
//!   the text, or the `section` column) exists in the spec file and has a marker in its header or its
//!   first sentence. Anything less leaves the question open. The close cites the section header.
//!
//! Both go through `close_question`, so `reopen` undoes them, and neither touches a question the owner
//! reopened (`reopened_at` set) or answered (only `open` rows are ever closed).

use std::collections::HashMap;
use std::sync::LazyLock;

use regex::Regex;
use sqlx::SqlitePool;

use super::answered_in_spec::AnswerHost;
use super::store::{self, StoreError};
use super::triage_rules::{Reason, close_question};

/// The prefix `extract.rs` writes for an extractor failure.
const EXTRACTOR_PREFIX: &str = "Extraction needs owner input:";

/// Lower-case markers of an inherited / left-open point.
const MARKERS: [&str; 6] = [
    "left open",
    "inherited",
    "not resolved here",
    "em aberto",
    "herdado",
    "não resolvido aqui",
];

static CITE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"§\s*(\d+(?:\.\d+)*)").expect("valid regex"));
static LEADING_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\s*§?\s*(\d+(?:\.\d+)*)").expect("valid regex"));

fn has_marker(text: &str) -> bool {
    let lower = text.to_lowercase();
    MARKERS.iter().any(|marker| lower.contains(marker))
}

fn is_extractor_error(text: &str) -> bool {
    text.trim_start().starts_with(EXTRACTOR_PREFIX)
}

/// A section of the spec: its header line (without the `#`s) and its first sentence.
struct Section {
    header: String,
    first_sentence: String,
}

/// The header number a section label starts with (`12`, `0.1`), when it does.
fn header_number(header: &str) -> Option<&str> {
    let number = LEADING_NUMBER.captures(header)?.get(1)?;
    // `12.` ends the number at the dot; `12a` is not the number 12.
    let continues = header[number.end()..]
        .chars()
        .next()
        .is_some_and(|c| c.is_alphanumeric());
    (!continues).then(|| number.as_str())
}

fn parse_sections(text: &str) -> Vec<Section> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (at, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        let hashes = trimmed.chars().take_while(|c| *c == '#').count();
        if hashes == 0 || hashes > 6 || !trimmed[hashes..].starts_with(char::is_whitespace) {
            continue;
        }
        let header = trimmed[hashes..].trim().to_owned();
        let mut body = String::new();
        for next in &lines[at + 1..] {
            let next = next.trim();
            if next.starts_with('#') || (next.is_empty() && !body.is_empty()) {
                break;
            }
            if !next.is_empty() {
                body.push_str(next);
                body.push(' ');
            }
        }
        out.push(Section {
            header,
            first_sentence: first_sentence(&body),
        });
    }
    out
}

fn first_sentence(body: &str) -> String {
    let body = body.trim();
    let chars: Vec<(usize, char)> = body.char_indices().collect();
    for (i, (at, c)) in chars.iter().enumerate() {
        if matches!(c, '.' | '!' | '?') && chars.get(i + 1).is_none_or(|(_, n)| n.is_whitespace()) {
            return body[..at + c.len_utf8()].to_owned();
        }
    }
    body.to_owned()
}

/// The section numbers (or header text) a question cites: the `section` column first, then every `§N`
/// in the text.
fn cited(question: &str, section: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(section) = section.map(str::trim).filter(|s| !s.is_empty()) {
        match LEADING_NUMBER.captures(section).and_then(|c| c.get(1)) {
            Some(number) => out.push(number.as_str().to_owned()),
            None => out.push(section.to_owned()),
        }
    }
    out.extend(CITE.captures_iter(question).map(|c| c[1].to_owned()));
    out
}

fn find_section<'a>(sections: &'a [Section], cite: &str) -> Option<&'a Section> {
    sections.iter().find(|s| {
        header_number(&s.header).is_some_and(|n| n == cite)
            || s.header.trim().eq_ignore_ascii_case(cite)
    })
}

/// The header of the cited section when the question is provably an inherited point: a marker in the
/// question, and the first cited section that exists has a marker in its header or first sentence.
fn inherited_header(question: &str, section: Option<&str>, spec_text: &str) -> Option<String> {
    if !has_marker(question) {
        return None;
    }
    let sections = parse_sections(spec_text);
    let found = cited(question, section)
        .iter()
        .find_map(|cite| find_section(&sections, cite))?;
    (has_marker(&found.header) || has_marker(&found.first_sentence)).then(|| found.header.clone())
}

type Row = (
    String,
    String,
    String,
    Option<String>,
    String,
    Option<String>,
);

const ROWS: &str = "SELECT id, spec_id, question, section, status, reopened_at \
     FROM spec_questions WHERE id LIKE 'sq-%' ORDER BY created_at, id";

/// Rule `extractor_error`: closes the open, never reopened questions that are extractor failures.
/// Returns how many it closed.
pub(super) async fn close_extractor_errors(
    pool: &SqlitePool,
    run_id: &str,
) -> Result<usize, StoreError> {
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT id, question FROM spec_questions \
         WHERE status = 'open' AND reopened_at IS NULL AND id LIKE 'sq-%' \
         AND question LIKE '%Extraction needs owner input:%' ORDER BY created_at, id",
    )
    .fetch_all(pool)
    .await?;
    let mut closed = 0;
    for (id, question) in rows {
        if is_extractor_error(&question)
            && close_question(pool, run_id, &id, Reason::NotAQuestion, None).await?
        {
            closed += 1;
        }
    }
    Ok(closed)
}

/// Spec texts by spec id, read once per pass; `None` when the spec or its file is unreadable.
async fn spec_text(
    pool: &SqlitePool,
    host: &dyn AnswerHost,
    cache: &mut HashMap<String, Option<String>>,
    spec_id: &str,
) -> Result<Option<String>, StoreError> {
    if let Some(known) = cache.get(spec_id) {
        return Ok(known.clone());
    }
    let text = match store::get_spec(pool, spec_id).await? {
        Some(spec) => host.spec_text(&spec).await,
        None => None,
    };
    cache.insert(spec_id.to_owned(), text.clone());
    Ok(text)
}

/// Rule `inherited_point`: closes the open, never reopened questions that cite a marked section of
/// their spec. A spec whose text cannot be read leaves its questions open. Returns how many it closed.
pub(super) async fn close_inherited(
    pool: &SqlitePool,
    run_id: &str,
    host: &dyn AnswerHost,
) -> Result<usize, StoreError> {
    let rows: Vec<Row> = sqlx::query_as(ROWS).fetch_all(pool).await?;
    let mut cache = HashMap::new();
    let mut closed = 0;
    for (id, spec_id, question, section, status, reopened_at) in rows {
        if status != "open" || reopened_at.is_some() || !has_marker(&question) {
            continue;
        }
        let Some(text) = spec_text(pool, host, &mut cache, &spec_id).await? else {
            continue;
        };
        let Some(header) = inherited_header(&question, section.as_deref(), &text) else {
            continue;
        };
        if close_question(pool, run_id, &id, Reason::Inherited, None).await? {
            sqlx::query("UPDATE spec_questions SET citation = ? WHERE id = ?")
                .bind(format!("§ {header}"))
                .bind(&id)
                .execute(pool)
                .await?;
            closed += 1;
        }
    }
    Ok(closed)
}

/// One row a dry run matched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DryHit {
    pub id: String,
    pub rule: &'static str,
    pub status: String,
    /// Whether a real pass would close it now: `open` and never reopened.
    pub would_close: bool,
    /// The cited section header (`inherited_point` only).
    pub header: Option<String>,
    pub question: String,
}

/// Evaluates both rules over every `sq-*` question, open, closed or answered, and changes nothing.
/// Hits of status `answered` are matches a real pass never acts on (it only closes `open` rows); the
/// listing shows them so the owner can see there are none. Without a host `inherited_point` matches
/// nothing.
pub async fn dry_run(
    pool: &SqlitePool,
    host: Option<&dyn AnswerHost>,
) -> Result<Vec<DryHit>, StoreError> {
    let rows: Vec<Row> = sqlx::query_as(ROWS).fetch_all(pool).await?;
    let mut cache = HashMap::new();
    let mut hits = Vec::new();
    for (id, spec_id, question, section, status, reopened_at) in rows {
        let would_close = status == "open" && reopened_at.is_none();
        let (rule, header) = if is_extractor_error(&question) {
            ("extractor_error", None)
        } else if let (true, Some(host)) = (has_marker(&question), host) {
            let Some(text) = spec_text(pool, host, &mut cache, &spec_id).await? else {
                continue;
            };
            match inherited_header(&question, section.as_deref(), &text) {
                Some(header) => ("inherited_point", Some(header)),
                None => continue,
            }
        } else {
            continue;
        };
        hits.push(DryHit {
            id,
            rule,
            status,
            would_close,
            header,
            question,
        });
    }
    Ok(hits)
}

/// The listing for a report: one line per hit, then the count of hits on `answered` questions.
pub fn render_dry_run(hits: &[DryHit]) -> String {
    let mut out = String::new();
    for hit in hits {
        let header = hit.header.as_deref().unwrap_or("-");
        let question: String = hit.question.chars().take(100).collect();
        out.push_str(&format!(
            "{} | {} | {} | close={} | {} | {}\n",
            hit.id, hit.rule, hit.status, hit.would_close, header, question
        ));
    }
    let answered = hits.iter().filter(|h| h.status == "answered").count();
    out.push_str(&format!("hits on answered questions: {answered}\n"));
    out
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::spec_backlog::answer_check::{CallBudget, ClassifierRequest};
    use crate::spec_backlog::model::Spec;
    use crate::spec_backlog::triage_rules::{reopen, run_rules, run_rules_with};

    const SPEC: &str = "# T\n\n## 11 Done\nThis is settled.\n\n\
        ## 12 Em aberto (herdado)\nNothing more here.\n\n\
        ## 13 Plain\nLeft open for later, says the first sentence. More.\n\n\
        ## 14 Other\nFirst. Inherited later on.\n";

    struct Host {
        budget: Mutex<CallBudget>,
    }

    #[async_trait::async_trait]
    impl AnswerHost for Host {
        async fn classify(&self, _: &Spec, _: &ClassifierRequest) -> Result<String, String> {
            Err("not used".into())
        }
        async fn spec_text(&self, _: &Spec) -> Option<String> {
            Some(SPEC.to_owned())
        }
        fn budget(&self) -> &Mutex<CallBudget> {
            &self.budget
        }
    }

    fn host() -> Host {
        Host {
            budget: Mutex::new(CallBudget::default()),
        }
    }

    async fn setup(pool: &SqlitePool) -> String {
        store::upsert_by_path(pool, None, "a.md", "T", "sha-1")
            .await
            .unwrap()
            .id
    }

    async fn add(pool: &SqlitePool, id: &str, spec: &str, text: &str, section: Option<&str>) {
        sqlx::query(
            "INSERT INTO spec_questions (id, spec_id, question, status, created_at, section) \
             VALUES (?, ?, ?, 'open', '2026-01-01T00:00:00Z', ?)",
        )
        .bind(id)
        .bind(spec)
        .bind(text)
        .bind(section)
        .execute(pool)
        .await
        .unwrap();
    }

    async fn state(pool: &SqlitePool, id: &str) -> (String, Option<String>, Option<String>) {
        sqlx::query_as("SELECT status, closed_reason, closed_by FROM spec_questions WHERE id = ?")
            .bind(id)
            .fetch_one(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn extractor_errors_close_as_not_a_question_and_others_stay() {
        let pool = crate::testdb::fresh_pool().await;
        let spec = setup(&pool).await;
        add(
            &pool,
            "sq-1",
            &spec,
            "Extraction needs owner input: bad json",
            None,
        )
        .await;
        add(&pool, "sq-2", &spec, "Should it be opt-in?", None).await;
        add(
            &pool,
            "sq-3",
            &spec,
            "Why \"Extraction needs owner input:\" here?",
            None,
        )
        .await;
        let report = run_rules(&pool, false).await.unwrap();
        assert_eq!(report.closed.get("not_a_question"), Some(&1));
        let (status, reason, by) = state(&pool, "sq-1").await;
        assert_eq!(status, "closed");
        assert_eq!(reason.as_deref(), Some("not_a_question"));
        assert_eq!(by.as_deref(), Some("rule:extractor_error"));
        assert_eq!(state(&pool, "sq-2").await.0, "open");
        assert_eq!(state(&pool, "sq-3").await.0, "open");
    }

    #[tokio::test]
    async fn a_reopened_extractor_error_is_not_closed_again() {
        let pool = crate::testdb::fresh_pool().await;
        let spec = setup(&pool).await;
        add(
            &pool,
            "sq-1",
            &spec,
            "Extraction needs owner input: x",
            None,
        )
        .await;
        run_rules(&pool, false).await.unwrap();
        reopen(&pool, "sq-1", "owner").await.unwrap();
        assert_eq!(state(&pool, "sq-1").await.0, "open");
        assert_eq!(run_rules(&pool, false).await.unwrap().total_closed(), 0);
        assert_eq!(state(&pool, "sq-1").await.0, "open");
    }

    #[tokio::test]
    async fn inherited_points_close_only_with_a_marked_section_and_cite_its_header() {
        let pool = crate::testdb::fresh_pool().await;
        let spec = setup(&pool).await;
        let h = host();
        // Marked question, marked header (by § in the text).
        add(
            &pool,
            "sq-1",
            &spec,
            "How to handle mixed languages? (§12, left open)",
            None,
        )
        .await;
        // Marked question, section column, marked first sentence.
        add(&pool, "sq-2", &spec, "Pick one? (inherited)", Some("13")).await;
        // Marked question but the cited section is not marked.
        add(&pool, "sq-3", &spec, "Pick one? (§11, left open)", None).await;
        // Marked question but no section cited, or one that does not exist.
        add(&pool, "sq-4", &spec, "Pick one? (herdado)", None).await;
        add(&pool, "sq-5", &spec, "Pick one? (§99, em aberto)", None).await;
        // Marker only in the body past the first sentence.
        add(&pool, "sq-6", &spec, "Pick one? (§14, inherited)", None).await;
        // Marked section but no marker in the question.
        add(&pool, "sq-7", &spec, "Pick one? (§12)", None).await;
        let report = run_rules_with(&pool, false, Some(&h)).await.unwrap();
        assert_eq!(report.closed.get("inherited"), Some(&2));
        for id in ["sq-1", "sq-2"] {
            let (status, reason, by) = state(&pool, id).await;
            assert_eq!(status, "closed");
            assert_eq!(reason.as_deref(), Some("inherited"));
            assert_eq!(by.as_deref(), Some("rule:inherited_point"));
        }
        let citation: Option<String> =
            sqlx::query_scalar("SELECT citation FROM spec_questions WHERE id = 'sq-1'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert_eq!(citation.as_deref(), Some("§ 12 Em aberto (herdado)"));
        for id in ["sq-3", "sq-4", "sq-5", "sq-6", "sq-7"] {
            assert_eq!(state(&pool, id).await.0, "open", "{id}");
        }
    }

    #[tokio::test]
    async fn a_reopened_inherited_point_is_not_closed_again() {
        let pool = crate::testdb::fresh_pool().await;
        let spec = setup(&pool).await;
        let h = host();
        add(&pool, "sq-1", &spec, "Q? (§12, left open)", None).await;
        run_rules_with(&pool, false, Some(&h)).await.unwrap();
        assert_eq!(state(&pool, "sq-1").await.0, "closed");
        reopen(&pool, "sq-1", "owner").await.unwrap();
        let report = run_rules_with(&pool, false, Some(&h)).await.unwrap();
        assert_eq!(report.total_closed(), 0);
        assert_eq!(state(&pool, "sq-1").await.0, "open");
    }

    #[tokio::test]
    async fn without_a_host_the_inherited_rule_closes_nothing() {
        let pool = crate::testdb::fresh_pool().await;
        let spec = setup(&pool).await;
        add(&pool, "sq-1", &spec, "Q? (§12, left open)", None).await;
        assert_eq!(run_rules(&pool, false).await.unwrap().total_closed(), 0);
        assert_eq!(state(&pool, "sq-1").await.0, "open");
    }

    #[tokio::test]
    async fn the_dry_run_changes_nothing_and_never_would_close_an_answered_question() {
        let pool = crate::testdb::fresh_pool().await;
        let spec = setup(&pool).await;
        let h = host();
        add(&pool, "sq-1", &spec, "Q? (§12, left open)", None).await;
        add(
            &pool,
            "sq-2",
            &spec,
            "Extraction needs owner input: x",
            None,
        )
        .await;
        // Synthetic owner-answered rows that match both rules' text.
        add(&pool, "sq-3", &spec, "Q? (§12, left open)", None).await;
        add(
            &pool,
            "sq-4",
            &spec,
            "Extraction needs owner input: y",
            None,
        )
        .await;
        for id in ["sq-3", "sq-4"] {
            sqlx::query(
                "UPDATE spec_questions SET status = 'answered', answer = 'mine' WHERE id = ?",
            )
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        }
        let hits = dry_run(&pool, Some(&h)).await.unwrap();
        assert_eq!(hits.len(), 4);
        assert_eq!(hits.iter().filter(|x| x.would_close).count(), 2);
        assert!(
            hits.iter()
                .filter(|x| x.status == "answered")
                .all(|x| !x.would_close)
        );
        assert!(render_dry_run(&hits).contains("hits on answered questions: 2"));
        for id in ["sq-1", "sq-2"] {
            assert_eq!(state(&pool, id).await.0, "open");
        }
        // A real pass closes the two open rows and leaves the answered ones.
        run_rules_with(&pool, false, Some(&h)).await.unwrap();
        for id in ["sq-3", "sq-4"] {
            assert_eq!(state(&pool, id).await.0, "answered");
        }
        let closed: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM spec_questions WHERE status = 'closed' AND closed_by LIKE 'rule:%'",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(closed, 2);
    }
}
