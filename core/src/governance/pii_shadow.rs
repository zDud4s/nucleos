//! Watching what a local model would redact, without letting it redact anything.
//!
//! `redact.rs` enforces only what arithmetic proves (mod-97, issuer prefixes). A name has no check
//! digit, and a small local model that is wrong one time in ten cannot be given the power to cut
//! words out of a message.
//!
//! So this half only observes: it records what it would have removed and removes nothing, so the
//! rows can answer whether redacting a class would have cost anything a person needed.
//!
//! **What it reads is the whole safety argument.** Only columns the source keeps for ever: a
//! subject, a sender's name and the summary a local model wrote. Never `emails.body_text`, which
//! triage sets to NULL when done; an excerpt would outlive the body and undo that retention.
//!
//! Best-effort throughout: nothing here blocks a verdict or fails a triage run. Only an unreadable
//! answer is retried (up to `MAX_UNREADABLE_ATTEMPTS`), as a gap in the denominator, not a finding.

use serde::Deserialize;

/// Columns this pass is allowed to read, matching the CHECK constraint in migration 0059.
///
/// Duplicated between Rust and SQL deliberately; `column_list_matches_the_migration` keeps them equal.
pub const OBSERVABLE_COLUMNS: &[&str] = &["subject", "from_name", "triage_summary"];

/// How much of one field is shown to the model; third-party text needs a bound before it reaches a
/// context window.
const FIELD_CAP: usize = 2_000;

#[derive(Debug, Clone, PartialEq)]
pub struct Observation {
    pub class: String,
    pub excerpt: String,
    pub confidence: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct RawObservation {
    class: String,
    excerpt: String,
    #[serde(default)]
    confidence: Option<f64>,
}

/// The classes worth telling apart. Any other class lands in `other`, since it is a finding about
/// the prompt.
const KNOWN_CLASSES: &[&str] = &["name", "address", "health", "financial"];

/// The sampling grammar handed to Ollama, forcing the answer to BE the array this parses.
///
/// A schema, not `"format": "json"`: `"json"` constrains the answer to a JSON *object*, so the model
/// returns only the first finding, which `parse_observations` reads as unreadable.
fn answer_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "array",
        "items": {
            "type": "object",
            "properties": {
                "class": {"type": "string"},
                "excerpt": {"type": "string"},
                "confidence": {"type": "number"}
            },
            "required": ["class", "excerpt"]
        }
    })
}

/// The instruction given to the local model.
///
/// The `excerpt` requirement makes answers checkable: an invented name is an excerpt the source does
/// not contain, and `parse_observations` drops it. A substring test beats any wording here.
pub fn prompt_for(field: &str, text: &str) -> String {
    let capped: String = text.chars().take(FIELD_CAP).collect();
    format!(
        "Find personal data in the text below. Answer with a JSON array and nothing else. \
Each entry: {{\"class\": one of name|address|health|financial, \"excerpt\": the exact substring \
from the text, \"confidence\": 0.0 to 1.0}}. Copy each excerpt character for character from the \
text; do not paraphrase or translate it. The excerpt is the shortest span that is the personal \
data (a name, an address, one number), never the whole text.\n\
Report: any first name or full name of a person, even a bare \"Rafael\" (name); street addresses \
(address); diseases, diagnoses, medical specialties, exams, sick leave and medication names \
(health); IBANs, bank account numbers, payment card numbers and tax ids (financial).\n\
Never report: company, product, service or newsletter names (Microsoft, Amazon, Newsletter Tech); \
invoice, order, ticket or tracking numbers (Fatura 2026-0034, Order #88231); one-time verification \
codes; error codes; percentages, dates, times and amounts. None of these is financial data.\n\
If there is no personal data, answer [].\n\n\
Field: {field}\nText:\n{capped}"
    )
}

/// PURE: whether a `financial` excerpt could be an IBAN, a card number, a tax id or an account
/// number, judged by shape alone.
///
/// The model reports invoice numbers, short codes, hex error codes, percentages and amounts as
/// financial. Real identifiers carry at least nine digits (a NIF has nine), so the test is nine or
/// more digits and not a hex, amount or date shape. Checksums are deliberately not required: a
/// failed checksum would cost recall on real, mistyped data.
fn plausible_financial(excerpt: &str) -> bool {
    let text = excerpt.trim();
    let lower = text.to_lowercase();
    let is_hex = lower
        .strip_prefix("0x")
        .is_some_and(|rest| !rest.is_empty() && rest.chars().all(|c| c.is_ascii_hexdigit()));
    let is_amount = ["%", "eur", "€", "usd", "$"]
        .iter()
        .any(|unit| lower.ends_with(unit))
        || ["eur", "€", "$"].iter().any(|unit| lower.starts_with(unit));
    let b = text.as_bytes();
    let is_date = b.len() == 10
        && b.iter().enumerate().all(|(i, c)| {
            if i == 4 || i == 7 {
                *c == b'-'
            } else {
                c.is_ascii_digit()
            }
        });
    !is_hex && !is_amount && !is_date && text.chars().filter(char::is_ascii_digit).count() >= 9
}

/// PURE: the observations in a model's answer that are actually supported by the text.
///
/// Filters:
///
/// - An excerpt the source does not contain is a confabulation (the load-bearing check).
/// - An empty excerpt is a hit with no evidence.
/// - A confidence outside 0..=1 becomes `None`, not clamped: `95` meant percent.
///
/// Returns `None` when the answer could not be READ, which differs from `Some(vec![])` (the model
/// found nothing, a measurement). Recording a garbled reply as "found nothing" would be permanent:
/// the sweep's `NOT EXISTS` clause never revisits a summary that has a row.
pub fn parse_observations(answer: &str, source: &str) -> Option<Vec<Observation>> {
    let raw = serde_json::from_str::<Vec<RawObservation>>(answer.trim()).ok()?;

    let mut seen = std::collections::HashSet::new();
    let observations = raw
        .into_iter()
        .filter(|entry| !entry.excerpt.trim().is_empty())
        .filter(|entry| source.contains(entry.excerpt.trim()))
        .filter(|entry| entry.class != "financial" || plausible_financial(&entry.excerpt))
        .filter(|entry| seen.insert((entry.class.clone(), entry.excerpt.trim().to_string())))
        .map(|entry| Observation {
            class: if KNOWN_CLASSES.contains(&entry.class.as_str()) {
                entry.class
            } else {
                "other".to_string()
            },
            excerpt: entry.excerpt.trim().to_string(),
            confidence: entry.confidence.filter(|value| (0.0..=1.0).contains(value)),
        })
        .collect();
    Some(observations)
}

/// Specific medical terms (European Portuguese, a few English) the model is known to miss.
///
/// Deterministic and kept OUT of the prompt, where terms made the model worse. Generic words such as
/// "consulta", "análise", "exame", "diagnóstico" or "depressão" are deliberately absent: they appear
/// as "consulta jurídica", "análise de dados" or "depressão tropical". Matched case-insensitively
/// on word boundaries, so "tumor" does not match "tumores" (add the plural as its own entry).
const HEALTH_TERMS: &[&str] = &[
    "baixa médica",
    "atestado médico",
    "receita médica",
    "biópsia",
    "quimioterapia",
    "radioterapia",
    "oncologista",
    "cardiologia",
    "psiquiatra",
    "diabetes",
    "colesterol",
    "hipertensão",
    "asma",
    "cancro",
    "tumor",
    "internamento",
    "gravidez",
    "metformina",
    "metformin",
    "VIH",
    "HIV",
    "chemotherapy",
    "sick leave",
];

/// PURE: `health` findings from the dictionary, each excerpt the exact slice of `source` (so it
/// passes the verbatim rule, case included). Confidence is `None`: a dictionary hit has no score.
fn lexicon_health(source: &str) -> Vec<Observation> {
    let chars: Vec<(usize, char)> = source.char_indices().collect();
    let same = |a: char, b: char| a == b || a.to_lowercase().eq(b.to_lowercase());
    let mut found: Vec<Observation> = Vec::new();
    for term in HEALTH_TERMS {
        let term: Vec<char> = term.chars().collect();
        if chars.len() < term.len() {
            continue;
        }
        for start in 0..=chars.len() - term.len() {
            if start > 0 && chars[start - 1].1.is_alphanumeric() {
                continue;
            }
            let end = start + term.len();
            if end < chars.len() && chars[end].1.is_alphanumeric() {
                continue;
            }
            if !term
                .iter()
                .enumerate()
                .all(|(k, t)| same(chars[start + k].1, *t))
            {
                continue;
            }
            let from = chars[start].0;
            let to = chars.get(end).map_or(source.len(), |c| c.0);
            let excerpt = source[from..to].to_string();
            if !found.iter().any(|o| o.excerpt == excerpt) {
                found.push(Observation {
                    class: "health".to_string(),
                    excerpt,
                    confidence: None,
                });
            }
        }
    }
    found
}

/// PURE: the model's findings plus the dictionary's, deduplicated on (class, excerpt) with the
/// model's entry winning (it may carry a confidence).
fn merge_lexicon(mut model: Vec<Observation>, source: &str) -> Vec<Observation> {
    for extra in lexicon_health(source) {
        if !model
            .iter()
            .any(|o| o.class == extra.class && o.excerpt == extra.excerpt)
        {
            model.push(extra);
        }
    }
    model
}

/// Records observations, ignoring ones already recorded for the same source.
///
/// `INSERT OR IGNORE` against the unique index: re-triaging re-runs this pass over the same text and
/// must not double the counts.
pub async fn record(
    pool: &sqlx::SqlitePool,
    source_table: &str,
    source_id: i64,
    source_column: &str,
    observations: &[Observation],
    observed_at: &str,
) -> sqlx::Result<u64> {
    record_at_attempt(
        pool,
        source_table,
        source_id,
        source_column,
        observations,
        0,
        observed_at,
    )
    .await
}

/// The same write, at a numbered attempt.
///
/// Private: `attempt` is part of the unique index, so a non-zero value for a real observation would
/// defeat de-duplication. Only the retry of an unreadable answer may number a row.
async fn record_at_attempt(
    pool: &sqlx::SqlitePool,
    source_table: &str,
    source_id: i64,
    source_column: &str,
    observations: &[Observation],
    attempt: i64,
    observed_at: &str,
) -> sqlx::Result<u64> {
    debug_assert!(
        OBSERVABLE_COLUMNS.contains(&source_column),
        "{source_column} is not a column this pass may read"
    );

    let mut written = 0;
    for observation in observations {
        let result = sqlx::query(
            "INSERT OR IGNORE INTO pii_observations
                 (source_table, source_id, source_column, class, excerpt, confidence, attempt,
                  observed_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(source_table)
        .bind(source_id)
        .bind(source_column)
        .bind(&observation.class)
        .bind(&observation.excerpt)
        .bind(observation.confidence)
        .bind(attempt)
        .bind(observed_at)
        .execute(pool)
        .await?;
        written += result.rows_affected();
    }
    Ok(written)
}

/// How many fields one sweep looks at, across every column together.
///
/// Bounded because each one is a model call, and the local model also answers triage and the chat.
/// A reasoning pass over one field takes about forty seconds, so six is about four minutes of every
/// fifteen. A slower catch-up only delays a decision that is months away.
///
/// Migration 0060's comment still says twenty: sqlx checksums applied migrations, so do not edit it
/// to match.
const SWEEP_BATCH: i64 = 6;

/// Whether the model reasons before answering; it is the difference between measuring and not.
///
/// Without thinking the model answers `[]` for a summary whose first word is a bare first name.
/// Measured on qwen3:14b (42 synthetic fields):
///
/// | mode                     | recall | precision | p50    | max     |
/// |--------------------------|--------|-----------|--------|---------|
/// | think on                 | 0.97   | 0.79      | 32.5 s | 220.8 s |
/// | think off                | 0.74   | 1.00      |  4.0 s |  46.7 s |
/// | off, think on if `[]`    | 0.86   | 0.77      | 19.6 s |  74.2 s |
///
/// Recall is what this pass exists for (a miss is a clean row nobody revisits) and false positives
/// are cheap to read off the table, so thinking stays on. Triage, which a person waits on, makes
/// the opposite trade; this background sweep must not, because a fast empty answer reads as
/// evidence there was nothing to find.
const THINK: bool = true;

/// How many times a summary the model garbled is offered to it again.
///
/// Zero retries would let one truncated answer drop a summary from the denominator for ever;
/// unlimited retries would let a deterministically unreadable summary block the batch from older mail.
const MAX_UNREADABLE_ATTEMPTS: i64 = 3;

/// How many timeouts in a row mean the endpoint is gone rather than the field being slow.
///
/// A blackholed Ollama stalls on EVERY field; recording each as an `unreadable` attempt would push a
/// cohort of never-seen fields past `MAX_UNREADABLE_ATTEMPTS` and exclude them for ever. So a
/// timeout is held, and becomes an attempt only once a later field in the same sweep comes back (the
/// endpoint proving it is alive). This many in a row without that proof end the sweep with nothing
/// recorded, as a refused connection does.
///
/// Lower than `MAX_UNREADABLE_ATTEMPTS` on purpose: being wrong here costs one sweep retried in
/// fifteen minutes, the other way costs data no later pass repairs.
const MAX_CONSECUTIVE_TIMEOUTS: usize = 2;

/// How often a sweep runs. Slow on purpose: nothing waits for it.
const SWEEP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(900);

/// How long one whole sweep may run before it stops and waits for the next tick.
///
/// The batch count alone bounds nothing. On qwen3:14b a reasoning call has a p95 of about 104 s, so
/// six calls fit 720 s, under the 900 s period. A field is only started before the deadline, so one
/// slow call can overrun it by up to `SWEEP_REQUEST_TIMEOUT`, which `MissedTickBehavior::Delay`
/// absorbs. Fields not reached wait for the next sweep.
const SWEEP_DEADLINE: std::time::Duration = std::time::Duration::from_secs(720);

/// How long one field may occupy the model before the sweep gives up on it.
///
/// A hang detector, not a budget: it must stay above the slowest observed reasoning call (220 s on
/// qwen3:14b), or a slow field is recorded as a timeout and counted against
/// `MAX_UNREADABLE_ATTEMPTS`. It only needs to catch a stalled generation.
const SWEEP_REQUEST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(360);

/// Observes the summaries triage has written and not yet been looked at.
///
/// A sweep rather than a step inside triage: a model call on the triage path would turn an
/// observation's failure into a verdict's failure, and a slow local model into slow mail.
///
/// Returns how many observations were written, for the log line.
pub async fn observe_pending(
    pool: &sqlx::SqlitePool,
    client: &reqwest::Client,
    base_url: &str,
    model: &str,
    now: &str,
) -> sqlx::Result<u64> {
    // One budget across every column, SHARED OUT rather than handed to the first column that asks:
    // `subject` has a row for every message, so serving columns in order would starve the others.
    // The remainder goes to whoever still has work, so a caught-up column costs nothing.
    //
    // Bounded in TIME as well as count: six fields at the per-request timeout exceed the period, and
    // only a deadline stops one sweep from running into the next.
    let deadline = tokio::time::Instant::now() + SWEEP_DEADLINE;
    let local = LocalModel {
        client,
        base_url,
        model,
    };
    let mut written = 0;
    let share = (SWEEP_BATCH / OBSERVABLE_COLUMNS.len() as i64).max(1);
    let mut spare = SWEEP_BATCH - share * OBSERVABLE_COLUMNS.len() as i64;
    for column in OBSERVABLE_COLUMNS {
        if tokio::time::Instant::now() >= deadline {
            tracing::info!(
                written,
                "pii shadow: sweep hit its deadline; the remaining columns wait for the next one"
            );
            break;
        }
        let (rows, spent, model_is_out) =
            observe_column(pool, &local, column, share + spare, deadline, now).await?;
        written += rows;
        if model_is_out {
            break;
        }
        spare = (share + spare - spent).max(0);
    }
    Ok(written)
}

/// Where the local model is and which one it is; bundled because they always travel together.
struct LocalModel<'a> {
    client: &'a reqwest::Client,
    base_url: &'a str,
    model: &'a str,
}

/// One column's share of a sweep. Returns what it wrote and how much of the budget it spent.
///
/// The column name is interpolated into the SQL rather than bound; that is safe only because it
/// comes from `OBSERVABLE_COLUMNS`, a const list in this file. The guard at the top of the body
/// keeps that true for any future caller.
async fn observe_column(
    pool: &sqlx::SqlitePool,
    local: &LocalModel<'_>,
    column: &str,
    budget: i64,
    deadline: tokio::time::Instant,
    now: &str,
) -> sqlx::Result<(u64, i64, bool)> {
    // A real check, not a `debug_assert`: it guards a column name interpolated into SQL, and must
    // exist in release builds.
    if !OBSERVABLE_COLUMNS.contains(&column) {
        tracing::error!(
            column,
            "pii shadow: refusing to sweep a column this pass may not read"
        );
        return Ok((0, 0, false));
    }

    // A summary that was READ is done, whatever was found; one the model garbled is retried up to
    // the cap (see `MAX_UNREADABLE_ATTEMPTS`).
    //
    // The next attempt number is `MAX(attempt) + 1`, not a count: if a row went missing a count
    // would re-use a taken number, `INSERT OR IGNORE` would swallow the write, and the summary would
    // be re-sent every sweep for ever.
    // `AssertSqlSafe` rests on the check above: `column` is an element of `OBSERVABLE_COLUMNS`, never
    // a caller's string or row content. Everything that varies with data is bound below.
    let pending: Vec<(i64, String, i64)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
        "SELECT e.id,
                e.{column},
                (SELECT COALESCE(MAX(o.attempt) + 1, 0) FROM pii_observations o
                  WHERE o.source_table = 'emails'
                    AND o.source_id = e.id
                    AND o.source_column = ?
                    AND o.class = 'unreadable') AS attempts
           FROM emails e
          WHERE e.{column} IS NOT NULL
            AND e.{column} <> ''
            AND NOT EXISTS (SELECT 1 FROM pii_observations o
                             WHERE o.source_table = 'emails'
                               AND o.source_id = e.id
                               AND o.source_column = ?
                               AND o.class <> 'unreadable')
            AND attempts < ?
          ORDER BY e.id DESC
          LIMIT ?"
    )))
    .bind(column)
    .bind(column)
    .bind(MAX_UNREADABLE_ATTEMPTS)
    .bind(budget)
    .fetch_all(pool)
    .await?;

    let mut written = 0;
    let mut spent = 0;
    // Timed-out fields awaiting proof the endpoint is alive (see `MAX_CONSECUTIVE_TIMEOUTS`); a
    // success drains it, so its length is the consecutive count.
    let mut deferred_timeouts: Vec<(i64, i64)> = Vec::new();
    for (id, summary, attempts) in pending {
        // Per field, not only per column: one column's share can outlast the period if the model is slow.
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        spent += 1;
        let answer = crate::execution::runner::ollama_chat(
            local.client,
            local.base_url,
            local.model,
            &prompt_for(column, &summary),
            serde_json::json!({"num_ctx": crate::models::local_ctx::local_num_ctx()}),
            Some(answer_schema()),
            THINK,
        )
        .await;

        let observations = match answer {
            // Only a parsed answer is merged: a garbled reply stays unrecorded, never a clean verdict.
            Ok(answer) => {
                parse_observations(&answer, &summary).map(|found| merge_lexicon(found, &summary))
            }

            // An interactive call preempted the model: not a timeout, an endpoint failure or a
            // result. Nothing is recorded for this field or those deferred behind a timeout, and the
            // sweep ends rather than queueing work behind the person who preempted it.
            Err(error) if crate::models::local_gate::is_preempted(&error) => {
                tracing::info!(
                    email_id = id,
                    column,
                    "pii shadow: preempted by an interactive call, retrying next sweep"
                );
                return Ok((written, spent - 1, true));
            }

            // A timeout is about THIS field, not necessarily the endpoint. Aborting on one would
            // retry the same field first every sweep (`ORDER BY id DESC`), so it is recorded as an
            // attempt (once the endpoint proves alive) and the unreadable cap moves it along.
            Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                tracing::warn!(
                    email_id = id,
                    column,
                    attempt = attempts + 1,
                    "pii shadow: the model did not answer in time for this field"
                );
                deferred_timeouts.push((id, attempts));
                if deferred_timeouts.len() >= MAX_CONSECUTIVE_TIMEOUTS {
                    tracing::warn!(
                        column,
                        timeouts = deferred_timeouts.len(),
                        "pii shadow: nothing has come back at all, so this is the endpoint and not \
                         the fields — ending the sweep without recording them"
                    );
                    return Ok((written, spent, true));
                }
                continue;
            }

            Err(error) => {
                // The likeliest permanent failure is `THINK` sent to a model with no thinking mode,
                // which the endpoint refuses; `ollama_message` carries the response body out so
                // this can be told apart from a network failure.
                let text = error.to_string();
                if text.contains("think") || text.contains("Think") {
                    tracing::error!(
                        %error,
                        model = local.model,
                        "pii shadow: this model has no thinking mode, and without one it finds \
                         nothing — name a model that reasons, or this pass cannot measure anything"
                    );
                } else {
                    tracing::warn!(%error, "pii shadow: local model unreachable, skipping this sweep");
                }
                // Out of the whole sweep, not just this column, so a stopped Ollama costs one attempt.
                return Ok((written, spent, true));
            }
        };

        // The endpoint answered (even a garbled answer proves it is alive), so the fields that timed
        // out before it really were slow; only now do they become attempts.
        for (timed_out, timed_out_attempts) in deferred_timeouts.drain(..) {
            written += record_at_attempt(
                pool,
                "emails",
                timed_out,
                column,
                &[Observation {
                    class: "unreadable".to_string(),
                    excerpt: String::new(),
                    confidence: None,
                }],
                timed_out_attempts,
                now,
            )
            .await?;
        }

        // An unreadable answer is recorded as `unreadable`: neither a finding nor a clean reading.
        // Leaving it unrecorded would deadlock the sweep on a batch the model always garbles,
        // never reaching older mail.
        let observations = match observations {
            Some(observations) => observations,
            None => {
                tracing::warn!(
                    email_id = id,
                    attempt = attempts + 1,
                    "pii shadow: answer could not be read"
                );
                written += record_at_attempt(
                    pool,
                    "emails",
                    id,
                    column,
                    &[Observation {
                        class: "unreadable".to_string(),
                        excerpt: String::new(),
                        confidence: None,
                    }],
                    attempts,
                    now,
                )
                .await?;
                continue;
            }
        };

        // Failed attempts go once the summary is read, so `tally` counts summaries rather than
        // attempts and the denominator is not inflated by the sweep's own flakiness.
        sqlx::query(
            "DELETE FROM pii_observations
              WHERE source_table = 'emails' AND source_id = ? AND source_column = ?
                AND class = 'unreadable'",
        )
        .bind(id)
        .bind(column)
        .execute(pool)
        .await?;

        // A clean summary is still marked as looked at, or every sweep reconsiders it. `none` is that
        // mark and also the denominator.
        let to_write = if observations.is_empty() {
            vec![Observation {
                class: "none".to_string(),
                excerpt: String::new(),
                confidence: None,
            }]
        } else {
            observations
        };
        written += record(pool, "emails", id, column, &to_write, now).await?;
    }

    // Anything still deferred is dropped, not written: without proof the endpoint was alive the
    // field is offered again next sweep. One retry beats a permanent hole in the denominator.
    Ok((written, spent, false))
}

/// Runs a sweep every `SWEEP_INTERVAL` for as long as the daemon is up.
pub async fn run_sweep_loop(pool: sqlx::SqlitePool, base_url: String, model: String) {
    // A client with a timeout: `reqwest::Client::new()` waits for ever, and a reasoning model can
    // stall mid-trace, leaving a sweep loop that never ticks again. `expect`, not a fallback to
    // `Client::new()`: builder failures are TLS or proxy misconfiguration, startup problems that
    // should look like one.
    let client = reqwest::Client::builder()
        .timeout(SWEEP_REQUEST_TIMEOUT)
        .build()
        .expect("HTTP client for the shadow sweep (check TLS and proxy environment)");
    let mut ticker = tokio::time::interval(SWEEP_INTERVAL);
    // No burst of missed ticks after an overrun: back-to-back sweeps would keep the local model busy
    // with triage and the chat queued behind a measurement nobody waits for.
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        ticker.tick().await;
        let now = chrono::Utc::now().to_rfc3339();
        match observe_pending(&pool, &client, &base_url, &model, &now).await {
            Ok(0) => {}
            Ok(written) => tracing::info!(written, "pii shadow: observations recorded"),
            Err(error) => tracing::warn!(%error, "pii shadow: sweep failed"),
        }
    }
}

/// What the observation window has seen, by column and class.
///
/// Broken down by column because the base rates differ: a `name` in `from_name` is nearly
/// structural, so summing would let that column dominate and the `none` denominator would mix
/// three populations.
pub async fn tally(pool: &sqlx::SqlitePool) -> sqlx::Result<Vec<(String, String, i64)>> {
    sqlx::query_as(
        "SELECT source_column, class, COUNT(*) FROM pii_observations
          GROUP BY source_column, class
          ORDER BY source_column, 3 DESC",
    )
    .fetch_all(pool)
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexicon_finds_exact_span_and_case() {
        let found = lexicon_health("Resultado da Biópsia da Ana; a baixa médica termina");
        let excerpts: Vec<&str> = found.iter().map(|o| o.excerpt.as_str()).collect();
        assert!(excerpts.contains(&"Biópsia"), "{excerpts:?}");
        assert!(excerpts.contains(&"baixa médica"), "{excerpts:?}");
        assert!(
            found
                .iter()
                .all(|o| o.class == "health" && o.confidence.is_none())
        );
    }

    #[test]
    fn lexicon_ignores_generic_words() {
        assert!(lexicon_health("consulta jurídica").is_empty());
        assert!(lexicon_health("análise de dados").is_empty());
    }

    #[test]
    fn lexicon_respects_word_boundaries() {
        assert!(lexicon_health("os tumores e o subtumor").is_empty());
        assert_eq!(lexicon_health("um tumor.").len(), 1);
    }

    #[test]
    fn merge_dedups_against_the_model() {
        let model = vec![Observation {
            class: "health".to_string(),
            excerpt: "diabetes".to_string(),
            confidence: Some(0.9),
        }];
        let merged = merge_lexicon(model, "exame de diabetes e colesterol");
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].confidence, Some(0.9));
    }

    async fn test_pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_shared_pool().await
    }

    /// The check the whole pass rests on: a model may quote a plausible name that is not in the text.
    #[test]
    fn an_excerpt_the_source_does_not_contain_is_dropped() {
        let source = "Rita asked about the July invoice";
        let answer = r#"[
            {"class":"name","excerpt":"Rita","confidence":0.9},
            {"class":"name","excerpt":"Joana","confidence":0.9}
        ]"#;

        let found = parse_observations(answer, source).expect("a JSON array parses");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].excerpt, "Rita");
    }

    #[test]
    fn financial_findings_without_a_financial_shape_are_dropped() {
        let source = "Fatura 2026-0034, code 482913, erro 0x80070005, ref 774201, desconto 30%,                       conta PT50 0018 0003 1234 5678 9015 8, NIF 123 456 789, cartao 4111 1111 1111 1111,                       ligar 912 345 678, 12345678 9 ZZ1, 4411-9087-2233, IBAN: DE89370400440532013000";
        let fake = ["2026-0034", "482913", "0x80070005", "774201", "30%"];
        let real = [
            "PT50 0018 0003 1234 5678 9015 8",
            "NIF 123 456 789",
            "4111 1111 1111 1111",
            "912 345 678",
            "12345678 9 ZZ1",
            "4411-9087-2233",
            "IBAN: DE89370400440532013000",
        ];
        let entries: Vec<String> = fake
            .iter()
            .chain(real.iter())
            .map(|e| format!(r#"{{"class":"financial","excerpt":"{e}"}}"#))
            .collect();
        let answer = format!("[{}]", entries.join(","));
        let found = parse_observations(&answer, source).expect("readable");
        let kept: Vec<&str> = found.iter().map(|o| o.excerpt.as_str()).collect();
        assert_eq!(kept, real);
    }

    #[test]
    fn the_financial_filter_leaves_other_classes_alone() {
        let source = "Rita 30%";
        let answer = r#"[{"class":"name","excerpt":"Rita"},{"class":"health","excerpt":"30%"}]"#;
        assert_eq!(
            parse_observations(answer, source).expect("readable").len(),
            2
        );
    }

    #[test]
    fn an_unknown_class_is_kept_as_other_rather_than_dropped() {
        let source = "meeting at Rua das Flores 3";
        let answer = r#"[{"class":"postal_code","excerpt":"Rua das Flores 3"}]"#;

        let found = parse_observations(answer, source).expect("a JSON array parses");
        assert_eq!(found[0].class, "other");
        assert_eq!(found[0].confidence, None);
    }

    /// A model that answered `95` meant percent. Clamping would record it as certainty; dropping it
    /// records that there was no usable confidence, which is true.
    #[test]
    fn a_confidence_outside_zero_to_one_is_dropped_not_clamped() {
        let source = "Rita";
        for raw in ["95", "-1", "1.5"] {
            let answer = format!(r#"[{{"class":"name","excerpt":"Rita","confidence":{raw}}}]"#);
            assert_eq!(
                parse_observations(&answer, source).unwrap()[0].confidence,
                None
            );
        }
        let answer = r#"[{"class":"name","excerpt":"Rita","confidence":0.4}]"#;
        assert_eq!(
            parse_observations(answer, source).unwrap()[0].confidence,
            Some(0.4)
        );
    }

    /// An unreadable answer must be distinguishable from "found nothing". Recording it as clean
    /// would be permanent, and would inflate the denominator with summaries nobody could read.
    #[test]
    fn an_answer_that_is_not_a_json_array_is_unreadable_rather_than_clean() {
        for answer in ["", "sorry, I cannot", "{}", "[{\"class\":\"name\"}]"] {
            assert_eq!(parse_observations(answer, "Rita"), None, "{answer:?}");
        }
        // The contrast: an empty array IS a reading, and it is the one that counts as clean.
        assert_eq!(parse_observations("[]", "Rita"), Some(Vec::new()));
    }

    #[test]
    fn empty_excerpts_and_duplicates_are_dropped() {
        let source = "Rita and Rita";
        let answer = r#"[
            {"class":"name","excerpt":"Rita"},
            {"class":"name","excerpt":"Rita"},
            {"class":"name","excerpt":"  "}
        ]"#;
        assert_eq!(parse_observations(answer, source).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn re_observing_the_same_source_does_not_double_the_count() {
        let pool = test_pool().await;
        let observations = vec![Observation {
            class: "name".to_string(),
            excerpt: "Rita".to_string(),
            confidence: Some(0.8),
        }];

        let first = record(
            &pool,
            "emails",
            1,
            "subject",
            &observations,
            "2026-08-09T00:00:00Z",
        )
        .await
        .unwrap();
        let second = record(
            &pool,
            "emails",
            1,
            "subject",
            &observations,
            "2026-08-09T01:00:00Z",
        )
        .await
        .unwrap();

        assert_eq!((first, second), (1, 0));
        assert_eq!(
            tally(&pool).await.unwrap(),
            vec![("subject".to_string(), "name".to_string(), 1)]
        );
    }

    type SeenBodies = std::sync::Arc<std::sync::Mutex<Vec<serde_json::Value>>>;

    /// Stands up a stub Ollama that answers the same body every time, and records what it was sent.
    async fn stub_ollama_capturing(answer: &'static str) -> (String, SeenBodies) {
        let seen: SeenBodies = SeenBodies::default();
        let recorder = seen.clone();
        let app = axum::Router::new().fallback(axum::routing::post(
            move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorder = recorder.clone();
                async move {
                    recorder.lock().unwrap().push(body);
                    axum::Json(serde_json::json!({
                        "message": {"role": "assistant", "content": answer}
                    }))
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        (format!("http://{address}"), seen)
    }

    async fn stub_ollama(answer: &'static str) -> String {
        stub_ollama_capturing(answer).await.0
    }

    /// The wire format, read from the wire: a stub answers whatever it is told, so only the request
    /// shows that `"format": "json"` (a JSON OBJECT) was not sent instead of an array schema.
    #[tokio::test]
    async fn the_request_asks_for_an_array_and_not_merely_for_json() {
        let pool = test_pool().await;
        triaged_email(&pool, 1, "resumo").await;
        let (base, seen) = stub_ollama_capturing("[]").await;

        observe_pending(
            &pool,
            &reqwest::Client::new(),
            &base,
            "m",
            "2026-08-09T00:00:00Z",
        )
        .await
        .unwrap();

        let body = &seen.lock().unwrap()[0];
        assert_eq!(
            body["format"]["type"], "array",
            "the grammar must force an array; {body}"
        );
        assert_eq!(body["format"]["items"]["required"][0], "class");
        // Stated explicitly: Ollama truncates silently against its own default window.
        assert_eq!(
            body["options"]["num_ctx"],
            crate::models::local_ctx::local_num_ctx() as i64
        );
        assert_eq!(body["options"]["num_ctx"], 8192);
        // Decides whether this pass can see anything: without reasoning the model answers `[]` to a
        // sentence beginning with a name, invisibly, and nothing else in the suite would notice.
        assert_eq!(
            body["think"], true,
            "the sweep stopped asking the model to reason; {body}"
        );
    }

    /// A message with exactly ONE observable field filled (`subject` and `from_name` stay NULL), so
    /// retry-mechanics tests count one thing per message; column coverage has its own test.
    async fn triaged_email(pool: &sqlx::SqlitePool, id: i64, summary: &str) {
        sqlx::query(
            "INSERT INTO emails (id, message_id, mailbox, uidvalidity, uid, from_addr,
                                 received_at, ingested_at, direction, triage_class, triage_summary)
             VALUES (?, ?, 'INBOX', 1, ?, 'a@b', '2026-08-09T00:00:00Z',
                     '2026-08-09T00:00:00Z', 'inbound', 'info', ?)",
        )
        .bind(id)
        .bind(format!("<{id}@b>"))
        .bind(id)
        .bind(summary)
        .execute(pool)
        .await
        .unwrap();
    }

    /// All three observable columns are swept, not just the summary, which holds triage verdicts
    /// with little personal data; a measurement pointed there reads like one that found nothing.
    #[tokio::test]
    async fn every_observable_column_is_swept() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO emails (id, message_id, mailbox, uidvalidity, uid, from_addr, from_name,
                                 subject, received_at, ingested_at, direction, triage_class,
                                 triage_summary)
             VALUES (1, '<a@b>', 'INBOX', 1, 1, 'a@b', 'Rita Melo', 'Consulta de quinta',
                     '2026-08-09T00:00:00Z', '2026-08-09T00:00:00Z', 'inbound', 'info', 'resumo')",
        )
        .execute(&pool)
        .await
        .unwrap();

        let stub = stub_ollama("[]").await;
        observe_pending(
            &pool,
            &reqwest::Client::new(),
            &stub,
            "m",
            "2026-08-09T00:00:00Z",
        )
        .await
        .unwrap();

        let mut seen: Vec<String> =
            sqlx::query_scalar("SELECT source_column FROM pii_observations ORDER BY source_column")
                .fetch_all(&pool)
                .await
                .unwrap();
        seen.dedup();
        let mut expected: Vec<String> = OBSERVABLE_COLUMNS.iter().map(|c| c.to_string()).collect();
        expected.sort();
        assert_eq!(seen, expected, "a column the table permits was never read");
    }

    /// One sweep spends one budget however many columns it spans, and every column gets a share.
    /// Every column must have more work than it can do, or the assertion proves nothing.
    #[tokio::test]
    async fn the_batch_is_a_budget_shared_across_columns() {
        let pool = test_pool().await;
        for id in 1..=(SWEEP_BATCH + 5) {
            sqlx::query(
                "INSERT INTO emails (id, message_id, mailbox, uidvalidity, uid, from_addr,
                                     from_name, subject, received_at, ingested_at, direction,
                                     triage_class, triage_summary)
                 VALUES (?, ?, 'INBOX', 1, ?, 'a@b', 'Rita', 'Assunto', '2026-08-11T00:00:00Z',
                         '2026-08-11T00:00:00Z', 'inbound', 'info', 'resumo')",
            )
            .bind(id)
            .bind(format!("<{id}@b>"))
            .bind(id)
            .execute(&pool)
            .await
            .unwrap();
        }

        let stub = stub_ollama("[]").await;
        let written = observe_pending(
            &pool,
            &reqwest::Client::new(),
            &stub,
            "m",
            "2026-08-11T00:00:00Z",
        )
        .await
        .unwrap();

        assert_eq!(written, SWEEP_BATCH as u64, "the sweep exceeded its budget");

        let mut per_column: Vec<(String, i64)> = sqlx::query_as(
            "SELECT source_column, COUNT(*) FROM pii_observations GROUP BY source_column
              ORDER BY source_column",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        per_column.sort();
        assert_eq!(
            per_column.len(),
            OBSERVABLE_COLUMNS.len(),
            "a column got no share of the budget: {per_column:?}"
        );
    }

    /// The sweep records a clean reading, so the same summary is not reconsidered for ever.
    #[tokio::test]
    async fn a_summary_the_model_read_as_clean_is_recorded_and_not_revisited() {
        let pool = test_pool().await;
        triaged_email(&pool, 1, "pedido de orçamento").await;
        let base = stub_ollama("[]").await;
        let client = reqwest::Client::new();

        let first = observe_pending(&pool, &client, &base, "m", "2026-08-09T00:00:00Z")
            .await
            .unwrap();
        let second = observe_pending(&pool, &client, &base, "m", "2026-08-09T01:00:00Z")
            .await
            .unwrap();

        assert_eq!((first, second), (1, 0), "a clean reading is written once");
        assert_eq!(
            tally(&pool).await.unwrap(),
            vec![("triage_summary".to_string(), "none".to_string(), 1)]
        );
    }

    /// A garbled answer is its own outcome, neither a finding nor a clean reading: `none` would
    /// count an unread summary as clean, and recording nothing would deadlock the sweep.
    #[tokio::test]
    async fn a_summary_the_model_garbled_is_recorded_as_unreadable_not_as_clean() {
        let pool = test_pool().await;
        triaged_email(&pool, 1, "pedido de orçamento").await;
        let client = reqwest::Client::new();

        let garbled = stub_ollama("I'm sorry, I cannot help with that.").await;
        let written = observe_pending(&pool, &client, &garbled, "m", "2026-08-09T00:00:00Z")
            .await
            .unwrap();

        assert_eq!(written, 1);
        assert_eq!(
            tally(&pool).await.unwrap(),
            vec![("triage_summary".to_string(), "unreadable".to_string(), 1)],
            "an unread summary must not be counted as clean"
        );

        // Retried, but only up to the cap, so an always-garbled summary cannot block older ones.
        for sweep in 1..MAX_UNREADABLE_ATTEMPTS {
            let again = observe_pending(&pool, &client, &garbled, "m", "2026-08-09T01:00:00Z")
                .await
                .unwrap();
            assert_eq!(
                again, 1,
                "sweep {sweep} did not retry an unreadable summary"
            );
        }

        let past_the_cap = observe_pending(&pool, &client, &garbled, "m", "2026-08-09T09:00:00Z")
            .await
            .unwrap();
        assert_eq!(past_the_cap, 0, "the sweep retries past its own cap");
        assert_eq!(
            tally(&pool).await.unwrap(),
            vec![(
                "triage_summary".to_string(),
                "unreadable".to_string(),
                MAX_UNREADABLE_ATTEMPTS
            )]
        );
    }

    /// A missing attempt number must not restart the counter: deriving the next attempt from
    /// `COUNT(*)` would re-use a taken number and `INSERT OR IGNORE` would swallow the write.
    #[tokio::test]
    async fn a_gap_in_the_attempt_numbers_does_not_restart_the_count() {
        let pool = test_pool().await;
        triaged_email(&pool, 1, "resumo").await;

        for attempt in [0, 2] {
            sqlx::query(
                "INSERT INTO pii_observations
                     (source_table, source_id, source_column, class, excerpt, attempt, observed_at)
                 VALUES ('emails', 1, 'triage_summary', 'unreadable', '', ?,
                         '2026-08-09T00:00:00Z')",
            )
            .bind(attempt)
            .execute(&pool)
            .await
            .unwrap();
        }

        let working = stub_ollama("[]").await;
        let written = observe_pending(
            &pool,
            &reqwest::Client::new(),
            &working,
            "m",
            "2026-08-09T01:00:00Z",
        )
        .await
        .unwrap();

        assert_eq!(
            written, 0,
            "three attempts were made and the summary was offered a fourth"
        );
    }

    /// A summary that failed once and then succeeded is counted as read, not left `unreadable`.
    #[tokio::test]
    async fn a_summary_that_reads_on_a_later_sweep_is_counted_properly() {
        let pool = test_pool().await;
        triaged_email(&pool, 1, "resumo").await;
        let client = reqwest::Client::new();

        let garbled = stub_ollama("not json").await;
        observe_pending(&pool, &client, &garbled, "m", "2026-08-09T00:00:00Z")
            .await
            .unwrap();

        let working = stub_ollama("[]").await;
        observe_pending(&pool, &client, &working, "m", "2026-08-09T01:00:00Z")
            .await
            .unwrap();

        // One summary, one row: `tally` must count summaries (`none` is the denominator), not attempts.
        assert_eq!(
            tally(&pool).await.unwrap(),
            vec![("triage_summary".to_string(), "none".to_string(), 1)],
            "a summary that eventually read is still counted as unread"
        );

        // And it is finished: a summary that was read is not offered again, whatever was found.
        let after = observe_pending(&pool, &client, &working, "m", "2026-08-09T02:00:00Z")
            .await
            .unwrap();
        assert_eq!(after, 0);
    }

    /// The sweep must reach older summaries even when the newest ones cannot be read.
    #[tokio::test]
    async fn unreadable_summaries_do_not_starve_the_ones_behind_them() {
        let pool = test_pool().await;
        triaged_email(&pool, 1, "o mais antigo").await;
        triaged_email(&pool, 2, "o mais recente").await;
        let client = reqwest::Client::new();

        let garbled = stub_ollama("not json").await;
        observe_pending(&pool, &client, &garbled, "m", "2026-08-09T00:00:00Z")
            .await
            .unwrap();

        let counts = tally(&pool).await.unwrap();
        assert_eq!(
            counts,
            vec![("triage_summary".to_string(), "unreadable".to_string(), 2)],
            "both summaries must have been looked at in one sweep"
        );
    }

    /// Answers nothing for the first `hang` requests, then answers normally.
    ///
    /// The sleep far exceeds any test timeout, so the caller gives up rather than the server
    /// refusing, which a stopped listener cannot reproduce.
    async fn stub_ollama_hanging_first(hang: usize, answer: &'static str) -> String {
        let seen = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let app = axum::Router::new().fallback(axum::routing::post(
            move |axum::Json(_): axum::Json<serde_json::Value>| {
                let seen = seen.clone();
                async move {
                    if seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst) < hang {
                        tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    }
                    axum::Json(serde_json::json!({
                        "message": {"role": "assistant", "content": answer}
                    }))
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        format!("http://{address}")
    }

    fn impatient_client() -> reqwest::Client {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(300))
            .build()
            .expect("a client with a timeout should build")
    }

    /// A hung endpoint must not be written down as fields the model read and could not parse.
    ///
    /// An `unreadable` row is only deleted by a later successful read, so rows invented while Ollama
    /// was blackholed would push fields past `MAX_UNREADABLE_ATTEMPTS` permanently.
    #[tokio::test]
    async fn an_endpoint_that_never_answers_records_nothing() {
        let pool = test_pool().await;
        triaged_email(&pool, 1, "o mais antigo").await;
        triaged_email(&pool, 2, "o mais recente").await;
        let hung = stub_ollama_hanging_first(usize::MAX, "[]").await;

        observe_pending(
            &pool,
            &impatient_client(),
            &hung,
            "m",
            "2026-08-09T00:00:00Z",
        )
        .await
        .unwrap();

        assert_eq!(
            tally(&pool).await.unwrap(),
            vec![],
            "a hung endpoint was recorded as though the model had looked and failed"
        );
    }

    /// A field dropped because an interactive call took the model is neither a timeout nor a result.
    #[tokio::test]
    async fn a_preempted_field_records_nothing_and_ends_the_sweep_early() {
        crate::models::local_gate::gated_in_test(async {
            let pool = test_pool().await;
            triaged_email(&pool, 1, "o mais antigo").await;
            triaged_email(&pool, 2, "o mais recente").await;
            let hung = stub_ollama_hanging_first(usize::MAX, "[]").await;
            // Far longer than the test lasts: only preemption can end the call early.
            let patient = reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(20))
                .build()
                .unwrap();
            let started = std::time::Instant::now();
            let sweep = crate::models::local_gate::background(observe_pending(
                &pool,
                &patient,
                &hung,
                "m",
                "2026-08-09T00:00:00Z",
            ));
            let interrupt = async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                crate::models::local_gate::run(async { Ok(()) })
                    .await
                    .unwrap();
            };
            let (swept, ()) = tokio::join!(sweep, interrupt);
            swept.unwrap();

            assert!(started.elapsed() < std::time::Duration::from_secs(10));
            assert_eq!(tally(&pool).await.unwrap(), vec![]);
        })
        .await;
    }

    /// Pairs with the hung-endpoint test: a timeout becomes an attempt once the endpoint proves it
    /// was alive, so one slow field is counted rather than blocking older ones for ever.
    #[tokio::test]
    async fn a_field_that_times_out_is_counted_once_the_endpoint_answers() {
        let pool = test_pool().await;
        triaged_email(&pool, 1, "o mais antigo").await;
        triaged_email(&pool, 2, "o mais recente").await;
        let slow_once = stub_ollama_hanging_first(1, "[]").await;

        observe_pending(
            &pool,
            &impatient_client(),
            &slow_once,
            "m",
            "2026-08-09T00:00:00Z",
        )
        .await
        .unwrap();

        let mut counts = tally(&pool).await.unwrap();
        counts.sort();
        assert_eq!(
            counts,
            vec![
                ("triage_summary".to_string(), "none".to_string(), 1),
                ("triage_summary".to_string(), "unreadable".to_string(), 1),
            ],
            "the slow field should be an attempt and the one behind it should have been read"
        );
    }

    /// The table must not outlive what it describes. Without the trigger, deleting a message would
    /// leave an excerpt of its subject behind for ever.
    #[tokio::test]
    async fn observations_go_when_their_message_goes() {
        let pool = test_pool().await;
        sqlx::query(
            "INSERT INTO emails (id, message_id, mailbox, uidvalidity, uid, from_addr, subject,
                                 received_at, ingested_at, direction)
             VALUES (7, '<a@b>', 'INBOX', 1, 1, 'a@b', 'Fatura', '2026-08-09T00:00:00Z',
                     '2026-08-09T00:00:00Z', 'inbound')",
        )
        .execute(&pool)
        .await
        .unwrap();
        record(
            &pool,
            "emails",
            7,
            "subject",
            &[Observation {
                class: "name".to_string(),
                excerpt: "Rita".to_string(),
                confidence: None,
            }],
            "2026-08-09T00:00:00Z",
        )
        .await
        .unwrap();

        sqlx::query("DELETE FROM emails WHERE id = 7")
            .execute(&pool)
            .await
            .unwrap();

        assert!(tally(&pool).await.unwrap().is_empty());
    }

    /// The database refuses a column this pass is not allowed to read, and `body_text` is the one
    /// that matters: triage nulls it, so an excerpt of it would outlive the body.
    #[tokio::test]
    async fn the_database_refuses_a_column_that_is_not_retained() {
        let pool = test_pool().await;
        let refused = sqlx::query(
            "INSERT INTO pii_observations
                 (source_table, source_id, source_column, class, excerpt, observed_at)
             VALUES ('emails', 1, 'body_text', 'name', 'Rita', '2026-08-09T00:00:00Z')",
        )
        .execute(&pool)
        .await;

        assert!(refused.is_err(), "body_text must never be observable");
    }

    /// The Rust list and the SQL constraint are two spellings of one rule.
    #[tokio::test]
    async fn column_list_matches_the_migration() {
        let pool = test_pool().await;
        for column in OBSERVABLE_COLUMNS {
            let accepted = sqlx::query(
                "INSERT INTO pii_observations
                     (source_table, source_id, source_column, class, excerpt, observed_at)
                 VALUES ('emails', 1, ?, 'name', 'Rita', '2026-08-09T00:00:00Z')",
            )
            .bind(column)
            .execute(&pool)
            .await;
            assert!(
                accepted.is_ok(),
                "{column} is allowed in Rust and not in SQL"
            );
        }
    }

    /// The prompt rules that cut think-on false positives, and the measured timing the sweep is sized
    /// from; neither is checkable from an outcome against a stub.
    #[test]
    fn the_prompt_carries_the_exclusions_and_the_timing_fits_the_measured_worst_case() {
        let prompt = prompt_for("subject", "x");
        for rule in [
            "shortest span",
            "bare \"Rafael\"",
            "Never report",
            "one-time verification codes",
            "medication names",
        ] {
            assert!(prompt.contains(rule), "the prompt lost its rule: {rule}");
        }
        // Slowest reasoning call observed was 220.8 s; the timeout keeps 1.5x headroom over it.
        assert!(SWEEP_REQUEST_TIMEOUT.as_secs_f64() >= 220.8 * 1.5);
        // Six calls at the measured p95 (~104 s) fit inside one sweep.
        assert!(SWEEP_DEADLINE.as_secs() as i64 >= SWEEP_BATCH * 104);
        assert!(SWEEP_DEADLINE < SWEEP_INTERVAL);
    }

    /// A subject is third-party text, so its length is the sender's choice. The probe character
    /// never appears in the instruction, so the count measures the field alone.
    #[test]
    fn the_prompt_bounds_a_field_that_arrived_from_outside() {
        let long = "q".repeat(FIELD_CAP * 2);
        let prompt = prompt_for("subject", &long);
        assert_eq!(prompt.matches('q').count(), FIELD_CAP);
    }
}
