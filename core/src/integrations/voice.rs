//! §spec pilar-de-voz
//!
//! The voice pillar's domain: what a transcript means, and what happens to it.
//!
//! Owns the `voice_captures` table's SQL and the `/voice/*` handlers. Audio capture, hotkeys,
//! clipboard and paste live in the shell (desktop session); spawning a transcriber is
//! `transcribe.rs`; talking to a local model is `runner.rs`. Here: apply the hints, ask for a
//! cleanup, decide whether to trust the answer, and remember it while it may exist.
//!
//! Deliberately NOT a run: a dictation is a free reflex that must keep working when the kill
//! switch is thrown and the budget is spent, so nothing here touches `runs`, `budget.rs`, `wip.rs`
//! or `attention.rs`.

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;

use crate::state::AppState;

pub mod synthetic;
pub mod turn;

/// Longest capture accepted, and therefore the size of the biggest request body.
///
/// Defined in the core, not the shell (`shell/src-tauri` is outside the workspace), so
/// `body_limit_agrees_with_max_duration` can see both it and the derived body limit. The shell
/// reads it from `GET /voice/config`.
pub const MAX_CAPTURE_SECONDS: u64 = 20 * 60;

/// 16 kHz mono 16-bit PCM: what Whisper wants, so resampling later could only lose information.
const SAMPLE_RATE: u64 = 16_000;
const BYTES_PER_SAMPLE: u64 = 2;
/// Canonical WAV header, plus room for the extra chunks some encoders insert.
const WAV_OVERHEAD_BYTES: u64 = 1024;

/// PURE: the request-body ceiling implied by `MAX_CAPTURE_SECONDS`.
///
/// Needed because a route without its own limit inherits axum's 2 MB default, and a twenty-minute
/// memo is roughly 38 MB.
pub fn max_body_bytes() -> usize {
    (MAX_CAPTURE_SECONDS * SAMPLE_RATE * BYTES_PER_SAMPLE + WAV_OVERHEAD_BYTES) as usize
}

/// How much shorter than the raw transcript a cleaned document may be before it is disbelieved.
///
/// A local model asked to tidy long text fails by dropping a chunk, which reads as a clean, shorter
/// document.
const MIN_CLEANUP_RATIO: f64 = 0.6;

/// Characters of transcript handed to the cleanup model at once.
///
/// Cleanup is chunked because a twenty-minute transcript exceeds a small model's context; sized so
/// chunk, prompt and answer all fit.
const CLEANUP_CHUNK_CHARS: usize = 2_000;

/// What voice cleanup requires from a model, read by `capabilities::missing_capabilities`. Only the
/// context-window floor: `local_ctx::local_num_ctx()` is clamped to the probed window at startup.
/// `none_of_the_three_roles_requires_more_than_the_window_today` fails if this claims more.
pub const CAPABILITY_REQUIREMENT: crate::capabilities::Requirement =
    crate::capabilities::Requirement {
        context_tokens: crate::models::local_ctx::MIN_LOCAL_NUM_CTX,
        tools: false,
        vision: false,
        structured_output: false,
    };

/// Which kind of capture this is. The discriminator on `voice_captures`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Short, pasted into whatever had focus, and expires.
    Dictation,
    /// Long, kept as a document until deleted.
    Memo,
    /// A turn of conversation: sent to the agent instead of pasted, and answered out loud.
    ///
    /// A kind of its own, not a flag: a conversation turn is a question to the agent, so there is no
    /// cleanup and no row of its own, and it gets an answer.
    Conversation,
    /// One segment of a turn somebody has not finished: transcribed, judged, and delivered nowhere.
    Segment,
    /// What a sentence being dictated sounds like SO FAR: transcribed, returned, and forgotten.
    ///
    /// Not `Segment`: `segment` strips the closing word from the tail, but in a dictation that is a
    /// word the person said, and eating it would silently lose data. A draft also needs no verdict.
    Draft,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Dictation => "dictation",
            Kind::Memo => "memo",
            Kind::Conversation => "conversation",
            Kind::Segment => "segment",
            Kind::Draft => "draft",
        }
    }
}

/// Whether the text a caller receives was cleaned, and if not, why not.
///
/// One flag, read by the API, the stored row and the shell's badge; separate booleans would drift.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum CleanupState {
    Cleaned,
    /// Delivered as transcribed. Either no cleanup model is armed, or the model could not be reached.
    Raw,
    /// A cleanup was REFUSED by a guard and the raw transcript was kept instead.
    ///
    /// Narrower than the meaning: the spelling is in `voice_captures.cleanup_state`'s CHECK
    /// constraint, so renaming needs a migration. Covers a cleanup that came back implausibly short
    /// and one that changed a number (see `accept_cleanup`).
    Shrunk,
}

impl CleanupState {
    fn as_str(self) -> &'static str {
        match self {
            CleanupState::Cleaned => "cleaned",
            CleanupState::Raw => "raw",
            CleanupState::Shrunk => "shrunk",
        }
    }
}

/// The voice pillar's process-wide settings, resolved once at startup like `EmailRuntime`.
///
/// One struct behind a single `AppState` field, like `EmailRuntime`; its `Default` means "off".
///
/// No `Debug`: it carries a transcriber trait object.
#[derive(Clone)]
pub struct VoiceRuntime {
    /// True only when a transcriber is actually configured — see `VoiceConfig::armed`.
    pub armed: bool,
    /// Retained so `health.rs` can report whether the program it names exists.
    pub stt_command: String,
    pub hints: Vec<String>,
    pub closing_words: Vec<String>,
    pub discard_phrase: String,
    pub confirm_words: Vec<String>,
    pub cleanup_prompt: String,
    pub retain_dictations_days: u8,
    /// The two chords, carried through so `GET /voice/config` can report them.
    ///
    /// The núcleo never listens for a hotkey (no desktop). It holds these because the shell must
    /// obey the same `~/.nucleos/voice.yaml` but cannot read that self-governing file itself.
    pub hotkey: String,
    pub memo_hotkey: String,
    /// `None` leaves cleanup unarmed, which yields raw transcripts rather than no transcripts.
    pub cleanup_model: Option<String>,
    pub ollama_base_url: String,
    /// Absent means there is nothing to transcribe with, which is the same thing as voice being off.
    pub transcriber: Option<Arc<dyn crate::transcribe::Transcriber>>,
    /// Retained beside the speaker, like `stt_command`, so `health.rs` can report a missing program.
    pub tts_command: String,
    /// The chord that toggles hands-free conversation, carried for the shell like the other two.
    pub conversation_hotkey: String,
    /// The chord that opens the Brain capture box, carried for the shell like the other three.
    pub capture_hotkey: String,
    /// Absent means the núcleo has no voice. NOT the same as voice being off — the conversation
    /// still happens, it is just read rather than heard (`VoiceConfig::speaks`).
    pub speaker: Option<Arc<dyn crate::integrations::speak::Speaker>>,
    /// Retained so cleanup reuses connections across dictations.
    pub client: reqwest::Client,
}

impl Default for VoiceRuntime {
    /// The pillar off — what every unconfigured context sees, tests included.
    fn default() -> Self {
        Self {
            armed: false,
            stt_command: String::new(),
            hints: Vec::new(),
            closing_words: vec!["câmbio".into()],
            discard_phrase: "risca isso".into(),
            confirm_words: vec!["sim".into()],
            cleanup_prompt: crate::config::DEFAULT_CLEANUP_PROMPT.to_string(),
            retain_dictations_days: 7,
            hotkey: String::new(),
            memo_hotkey: String::new(),
            cleanup_model: None,
            ollama_base_url: crate::execution::runner::OLLAMA_BASE_URL.to_string(),
            transcriber: None,
            tts_command: String::new(),
            conversation_hotkey: String::new(),
            capture_hotkey: String::new(),
            speaker: None,
            // Bounded, so a hung local model cannot hold a dictation for ever.
            client: reqwest::Client::builder()
                .timeout(std::time::Duration::from_secs(180))
                .build()
                .unwrap_or_else(|_| reqwest::Client::new()),
        }
    }
}

impl VoiceRuntime {
    pub fn from_config(config: &crate::config::VoiceConfig, cleanup_model: Option<String>) -> Self {
        Self {
            armed: config.armed(),
            stt_command: config.stt_command.clone(),
            hints: config.hints.clone(),
            closing_words: config.closing_words.clone(),
            discard_phrase: config.discard_phrase.clone(),
            confirm_words: config.confirm_words.clone(),
            cleanup_prompt: config.cleanup_prompt.clone(),
            retain_dictations_days: config.retain_dictations_days,
            hotkey: config.hotkey.clone(),
            memo_hotkey: config.memo_hotkey.clone(),
            cleanup_model,
            transcriber: transcriber_for(config),
            tts_command: config.tts_command.clone(),
            conversation_hotkey: config.conversation_hotkey.clone(),
            capture_hotkey: config.capture_hotkey.clone(),
            speaker: speaker_for(config),
            ..Self::default()
        }
    }
}

/// PURE: rewrites known terms the transcriber is likely to have mangled.
///
/// Runs on the RAW transcript, before cleanup. Matching is on whole words, case-insensitive, since
/// substring replacement would rewrite the inside of unrelated words.
pub fn apply_hints(raw: &str, hints: &[String]) -> String {
    if hints.is_empty() {
        return raw.to_string();
    }
    // Trimmed: a hint with a stray space folds to a form no token can equal and would silently match
    // nothing. Blank entries drop out for the same reason.
    let folded_hints = hints
        .iter()
        .filter_map(|hint| {
            let hint = hint.trim();
            (!hint.is_empty()).then(|| (fold_for_hint(hint), hint))
        })
        .collect::<Vec<_>>();
    if folded_hints.is_empty() {
        return raw.to_string();
    }

    raw.split_inclusive(|c: char| !c.is_alphanumeric())
        .map(|piece| {
            // Split the token from whatever punctuation or space closed it, so the tail survives.
            let boundary = piece
                .char_indices()
                .find(|(_, c)| !c.is_alphanumeric())
                .map_or(piece.len(), |(index, _)| index);
            let (word, tail) = piece.split_at(boundary);
            let folded_word = fold_for_hint(word);
            match folded_hints
                .iter()
                .find(|(folded, hint)| *folded == folded_word && **hint != *word)
            {
                Some((_, hint)) => format!("{hint}{tail}"),
                None => piece.to_string(),
            }
        })
        .collect()
}

/// PURE: the form two spellings of the same word share.
///
/// Folds case AND diacritics: a transcriber often drops the accent in Portuguese ("nucleo" for
/// "núcleo"), which an ASCII case-insensitive comparison would never match. Only folded forms are
/// compared; the hint's own spelling is written back.
fn fold_for_hint(word: &str) -> String {
    word.chars()
        .flat_map(char::to_lowercase)
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ã' | 'ä' => 'a',
            'é' | 'è' | 'ê' | 'ë' => 'e',
            'í' | 'ì' | 'î' | 'ï' => 'i',
            'ó' | 'ò' | 'ô' | 'õ' | 'ö' => 'o',
            'ú' | 'ù' | 'û' | 'ü' => 'u',
            'ç' => 'c',
            'ñ' => 'n',
            other => other,
        })
        .collect()
}

/// PURE: the form a CONTROL word is compared in — the hint fold, plus the punctuation a
/// transcriber puts at the end of an utterance.
///
/// Separate from `fold_for_hint` on purpose: trimming punctuation there would fold a hint like `C#`
/// to `c` and rewrite every standalone "c". Control words need the trim; hints must not have it.
///
/// `!c.is_alphanumeric()` rather than `is_ascii_punctuation`, because whisper emits `…` and `»`.
fn fold_control(word: &str) -> String {
    fold_for_hint(word)
        .trim_end_matches(|c: char| !c.is_alphanumeric())
        .to_string()
}

/// What one transcribed segment does to the turn it belongs to.
///
/// `Serialize` and lowercase because this crosses the wire to `shell/src/lib/turn-assembly.ts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    /// Accumulate and keep listening. Silence alone always lands here.
    Continues,
    /// Deliver everything accumulated, this segment included, minus the word itself.
    Closes,
    /// Ask to throw away everything since the last delivery.
    Discards,
    /// Yes to the question a `Discards` asked.
    Confirms,
}

/// PURE: whether a segment ended the turn, asked to discard it, confirmed a discard, or none.
///
/// Order is fixed: discard, then closing, then confirm. A spelling in two lists resolves as the
/// earlier one with no diagnostic.
///
/// Whole tokens, last position only, no fuzzy matching: a missed closing word costs a repetition,
/// while a false positive sends half a thought and cannot be taken back.
pub fn segment_verdict(
    segment: &str,
    closing: &[String],
    discard: &str,
    confirm: &[String],
) -> Verdict {
    let tokens: Vec<String> = segment.split_whitespace().map(fold_control).collect();
    let discard_tokens: Vec<String> = discard.split_whitespace().map(fold_control).collect();
    if !discard_tokens.is_empty() && tokens.ends_with(&discard_tokens) {
        return Verdict::Discards;
    }
    let Some(last) = tokens.last() else {
        return Verdict::Continues;
    };
    if closing.iter().any(|w| fold_control(w) == *last) {
        return Verdict::Closes;
    }
    if tokens.len() == 1 && confirm.iter().any(|w| fold_control(w) == *last) {
        return Verdict::Confirms;
    }
    Verdict::Continues
}

/// PURE: the segment without the control word that ended it.
///
/// Drops the last token ONLY when it is one of `closing`; any other text is returned whole.
pub fn strip_control_tail(segment: &str, closing: &[String]) -> String {
    let mut tokens: Vec<&str> = segment.split_whitespace().collect();
    let ends_with_control = tokens.last().is_some_and(|last| {
        closing
            .iter()
            .any(|w| fold_control(w) == fold_control(last))
    });
    if ends_with_control {
        tokens.pop();
    }
    tokens.join(" ")
}

/// PURE: the exact text handed to the cleanup model.
pub fn build_cleanup_prompt(instructions: &str, transcript: &str) -> String {
    format!("{instructions}\n\n=== BEGIN TRANSCRIPT ===\n{transcript}\n=== END TRANSCRIPT ===")
}

/// PURE: splits a transcript on sentence boundaries into pieces a small model can hold.
///
/// Sentence-first, so a chunk boundary does not split a sentence, but not sentence-only: a
/// transcript with no terminator is ONE sentence, and handed whole to the `num_ctx` window it is
/// truncated, so `accept_cleanup` rejects it and the ENTIRE memo falls back to raw. The budget is a
/// ceiling, not a preference. Counted in characters, not bytes.
pub fn chunk_transcript(text: &str, budget: usize) -> Vec<String> {
    // A zero budget would leave `split_oversized` with no cut it is allowed to make.
    let budget = budget.max(1);
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut current_chars = 0usize;
    for sentence in text.split_inclusive(['.', '!', '?', '\n']) {
        for piece in split_oversized(sentence, budget) {
            let piece_chars = piece.chars().count();
            if current_chars > 0 && current_chars + piece_chars > budget {
                chunks.push(std::mem::take(&mut current));
                current_chars = 0;
            }
            current.push_str(piece);
            current_chars += piece_chars;
        }
    }
    if !current.trim().is_empty() {
        chunks.push(current);
    }
    chunks
}

/// PURE: cuts one over-long sentence into pieces of at most `budget` characters.
///
/// Prefers the last space in each piece, so a word survives whole; a run with no space (a URL, a
/// path) is cut at the budget anyway. Indices come from `char_indices`, so a cut never lands inside
/// a multibyte character. `pub` so `speak.rs` cuts an over-long answer with the SAME logic.
pub fn split_oversized(sentence: &str, budget: usize) -> Vec<&str> {
    if sentence.chars().count() <= budget {
        return vec![sentence];
    }
    let mut pieces = Vec::new();
    let mut rest = sentence;
    while rest.chars().count() > budget {
        let hard = rest
            .char_indices()
            .nth(budget)
            .map_or(rest.len(), |(index, _)| index);
        let head = &rest[..hard];
        let cut = head
            .char_indices()
            .rev()
            .find(|(_, c)| c.is_whitespace())
            .map_or(hard, |(index, c)| index + c.len_utf8());
        // A piece whose only whitespace is its first character would otherwise loop forever.
        let cut = if cut == 0 { hard } else { cut };
        pieces.push(&rest[..cut]);
        rest = &rest[cut..];
    }
    if !rest.is_empty() {
        pieces.push(rest);
    }
    pieces
}

/// PURE: whether a cleaned transcript is plausible enough to hand back.
///
/// Two guards. Length catches a chunk silently going missing. Digits catch a small model rewriting
/// "7 days" as "seven days" despite a prompt prohibition, so the rule is enforced, not asked for.
pub fn accept_cleanup(raw: &str, cleaned: &str) -> bool {
    if cleaned.trim().is_empty() {
        return false;
    }
    if !digits_preserved(raw, cleaned) {
        return false;
    }
    let raw_len = raw.trim().chars().count() as f64;
    if raw_len == 0.0 {
        return true;
    }
    (cleaned.trim().chars().count() as f64 / raw_len) >= MIN_CLEANUP_RATIO
}

/// PURE: every run of digits in a transcript, in the order it appears.
///
/// Compared as an ordered list, so one comparison catches a number spelled out (`7` → `seven`), one
/// invented, and one moved.
fn digit_runs(text: &str) -> Vec<&str> {
    let mut runs = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find(|c: char| c.is_ascii_digit()) {
        let tail = &rest[start..];
        let end = tail
            .find(|c: char| !c.is_ascii_digit())
            .unwrap_or(tail.len());
        runs.push(&tail[..end]);
        rest = &tail[end..];
    }
    runs
}

/// Words that announce the speaker is replacing what they just said, with and without accents.
const SELF_CORRECTION_MARKERS: [&[&str]; 10] = [
    &["não", "espera"],
    &["nao", "espera"],
    &["aliás"],
    &["alias"],
    &["quer", "dizer"],
    &["digo"],
    &["no", "wait"],
    &["i", "mean"],
    &["sorry"],
    &["actually"],
];

/// PURE: whether `tail` -- the raw text right after a digit run -- opens with a self-correction
/// marker, allowing up to two words in between (a unit: "9 am no wait 10 am").
fn self_correction_follows(tail: &str) -> bool {
    let words: Vec<String> = tail
        .split_whitespace()
        .map(|w| {
            w.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect::<String>()
        })
        .filter(|w| !w.is_empty())
        .take(5)
        .collect();
    (0..3).any(|skip| {
        SELF_CORRECTION_MARKERS.iter().any(|marker| {
            words.len() >= skip + marker.len()
                && marker
                    .iter()
                    .zip(&words[skip..])
                    .all(|(expected, word)| word == expected)
        })
    })
}

/// PURE: whether the cleanup kept the transcript's numbers.
///
/// The digit runs must be equal, in order, except that a run may be DROPPED when the raw text has a
/// self-correction marker right after it ("9 am no wait 10 am" -> "10 am"). A run that is ADDED,
/// CHANGED or reordered is refused, as is a dropped run with no marker.
fn digits_preserved(raw: &str, cleaned: &str) -> bool {
    let kept = digit_runs(cleaned);
    let mut next = 0usize;
    for run in digit_runs(raw) {
        // `digit_runs` yields subslices of `raw`, so this recovers where the run ends.
        let end = run.as_ptr() as usize - raw.as_ptr() as usize + run.len();
        if kept.get(next) == Some(&run) {
            next += 1;
        } else if !self_correction_follows(&raw[end..]) {
            return false;
        }
    }
    next == kept.len()
}

/// PURE: the per-chunk guard; a refused chunk falls back to its own raw text, so one bad chunk does
/// not revert a whole memo. Returns the joined text (pieces trimmed, one space) and how many chunks
/// kept their cleanup.
fn merge_chunk_cleanups(chunks: &[String], answers: &[String]) -> (String, usize) {
    let mut merged = String::new();
    let mut accepted = 0usize;
    for (chunk, answer) in chunks.iter().zip(answers) {
        if accept_cleanup(chunk, answer.trim()) {
            merged.push_str(answer.trim());
            accepted += 1;
        } else {
            merged.push_str(chunk.trim());
        }
        merged.push(' ');
    }
    (merged, accepted)
}

/// A transcript plus what was done to it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Cleaned {
    pub text: String,
    pub state: CleanupState,
}

/// Asks the local model to tidy `raw`, and falls back to `raw` itself on any failure.
///
/// Unlike local email triage (which has no fallback, since falling back would send message bodies
/// to a remote model), falling back here only yields messier text that never leaves the machine.
/// The fallback does not hide: the returned state says `Raw`.
pub async fn clean_up(voice: &VoiceRuntime, raw: &str) -> Cleaned {
    let Some(model) = voice.cleanup_model.as_deref() else {
        return Cleaned {
            text: raw.to_string(),
            state: CleanupState::Raw,
        };
    };

    let chunks = chunk_transcript(raw, CLEANUP_CHUNK_CHARS);
    let mut answers = Vec::with_capacity(chunks.len());
    for chunk in &chunks {
        let answer = crate::execution::runner::ollama_chat(
            &voice.client,
            &voice.ollama_base_url,
            model,
            &build_cleanup_prompt(&voice.cleanup_prompt, chunk),
            serde_json::json!({"num_ctx": crate::models::local_ctx::local_num_ctx(), "temperature": 0}),
            // No grammar: cleanup is plain text in, plain text out.
            None,
            false,
        )
        .await;

        match answer {
            Ok(text) => answers.push(text),
            Err(error) => {
                tracing::warn!(%error, "voice: cleanup model unreachable; delivering the raw transcript");
                return Cleaned {
                    text: raw.to_string(),
                    state: CleanupState::Raw,
                };
            }
        }
    }

    // The guard runs per chunk: a refused chunk keeps its own raw text and the rest keep their cleanup.
    let (merged, accepted) = merge_chunk_cleanups(&chunks, &answers);
    if accepted > 0 {
        Cleaned {
            text: merged.trim().to_string(),
            state: CleanupState::Cleaned,
        }
    } else {
        tracing::warn!(
            "voice: every cleanup chunk was refused by the guard; keeping the raw transcript"
        );
        Cleaned {
            text: raw.to_string(),
            state: CleanupState::Shrunk,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, sqlx::FromRow)]
pub struct Capture {
    pub id: i64,
    pub kind: String,
    pub created_at: String,
    pub duration_ms: i64,
    pub raw_text: String,
    pub clean_text: Option<String>,
    pub cleanup_state: String,
    pub model: Option<String>,
}

async fn record(
    pool: &sqlx::SqlitePool,
    kind: Kind,
    duration: Duration,
    raw: &str,
    cleaned: &Cleaned,
    model: Option<&str>,
) -> Result<i64, sqlx::Error> {
    let stored_clean = match cleaned.state {
        CleanupState::Cleaned => Some(cleaned.text.as_str()),
        // Raw and Shrunk both mean no cleaned text worth keeping; `cleanup_state` carries the distinction.
        CleanupState::Raw | CleanupState::Shrunk => None,
    };
    let result = sqlx::query(
        "INSERT INTO voice_captures \
         (kind, created_at, duration_ms, raw_text, clean_text, cleanup_state, model) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
    )
    .bind(kind.as_str())
    .bind(chrono::Utc::now().to_rfc3339())
    .bind(duration.as_millis() as i64)
    .bind(raw)
    .bind(stored_clean)
    .bind(cleaned.state.as_str())
    .bind(model)
    .execute(pool)
    .await?;
    Ok(result.last_insert_rowid())
}

pub async fn list(pool: &sqlx::SqlitePool, kind: Kind) -> Result<Vec<Capture>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, kind, created_at, duration_ms, raw_text, clean_text, cleanup_state, model \
         FROM voice_captures WHERE kind = ? ORDER BY created_at DESC, id DESC",
    )
    .bind(kind.as_str())
    .fetch_all(pool)
    .await
}

/// Scoped by kind as well as id: `voice_captures.id` is ONE sequence shared by all kinds, so without
/// the kind clause the memo routes would serve and delete dictations.
pub async fn get(
    pool: &sqlx::SqlitePool,
    kind: Kind,
    id: i64,
) -> Result<Option<Capture>, sqlx::Error> {
    sqlx::query_as(
        "SELECT id, kind, created_at, duration_ms, raw_text, clean_text, cleanup_state, model \
         FROM voice_captures WHERE id = ? AND kind = ?",
    )
    .bind(id)
    .bind(kind.as_str())
    .fetch_optional(pool)
    .await
}

pub async fn delete(pool: &sqlx::SqlitePool, kind: Kind, id: i64) -> Result<bool, sqlx::Error> {
    let result = sqlx::query("DELETE FROM voice_captures WHERE id = ? AND kind = ?")
        .bind(id)
        .bind(kind.as_str())
        .execute(pool)
        .await?;
    Ok(result.rows_affected() > 0)
}

/// Deletes dictations past their retention cutoff. Memos are never touched.
///
/// Dictations expire so no permanent searchable record of everything said builds up; memos are
/// documents somebody asked to keep.
pub async fn prune(pool: &sqlx::SqlitePool, retain_days: u8) -> Result<u64, sqlx::Error> {
    let cutoff = (chrono::Utc::now() - chrono::Duration::days(i64::from(retain_days))).to_rfc3339();
    let result =
        sqlx::query("DELETE FROM voice_captures WHERE kind = 'dictation' AND created_at < ?")
            .bind(cutoff)
            .execute(pool)
            .await?;
    Ok(result.rows_affected())
}

/// How often retention runs while the daemon is up.
const PRUNE_INTERVAL_HOURS: u64 = 6;

/// Retention's own loop, spawned whether or not the pillar is armed.
///
/// Not gated on `armed`: dictations already stored must still expire after voice is switched off.
pub async fn run_retention_loop(state: AppState) {
    let mut ticker = tokio::time::interval(Duration::from_secs(PRUNE_INTERVAL_HOURS * 60 * 60));
    loop {
        ticker.tick().await;
        match prune(&state.pool, state.voice.retain_dictations_days).await {
            Ok(0) => {}
            Ok(removed) => tracing::info!(removed, "voice: pruned expired dictations"),
            Err(error) => tracing::warn!(%error, "voice: could not prune dictations"),
        }
    }
}

/// Why a capture produced no text.
#[derive(Debug, PartialEq, Eq)]
pub enum CaptureError {
    /// No transcriber is configured, so the capability does not exist on this machine.
    NotConfigured,
    /// The recording is longer than `MAX_CAPTURE_SECONDS`.
    TooLong,
    /// The transcriber ran and failed.
    Transcription(String),
    /// The transcriber succeeded and heard nothing — a muted microphone or the wrong input device.
    NothingHeard,
    /// A conversation turn arrived without naming a chat to hold it.
    ///
    /// Refused rather than defaulted: the núcleo has no window and no idea which chat is open.
    NoChat,
    /// The chat refused the turn, and this is what it said.
    Refused(String),
}

/// One recording's outcome: what was heard, and what was made of it.
///
/// `cleaned` is what the caller pastes; `raw` is kept as the evidence when cleanup made things worse.
#[derive(Debug, PartialEq, Eq)]
pub struct Captured {
    /// The transcript with hints applied, before any model saw it.
    pub raw: String,
    pub cleaned: Cleaned,
}

/// What the microphone actually said, with hints applied and nothing else done to it.
///
/// The shared front of the pipeline: a dictation goes on to cleanup, a conversation turn to the
/// agent. Hints apply to both, since the agent also needs "núcleo" rather than "nucleo".
async fn heard(
    voice: &VoiceRuntime,
    audio: &[u8],
    extension: &str,
    duration: Duration,
) -> Result<String, CaptureError> {
    let Some(transcriber) = voice.transcriber.as_ref() else {
        return Err(CaptureError::NotConfigured);
    };
    if duration.as_secs() > MAX_CAPTURE_SECONDS {
        return Err(CaptureError::TooLong);
    }

    let raw = transcriber
        .transcribe(audio, extension, duration)
        .await
        .map_err(|error| CaptureError::Transcription(error.to_string()))?;

    // Reported, never pasted: an empty string is indistinguishable from the feature being broken.
    if raw.trim().is_empty() {
        return Err(CaptureError::NothingHeard);
    }

    Ok(apply_hints(&raw, &voice.hints))
}

pub async fn capture(
    voice: &VoiceRuntime,
    audio: &[u8],
    extension: &str,
    duration: Duration,
) -> Result<Captured, CaptureError> {
    let hinted = heard(voice, audio, extension, duration).await?;
    let cleaned = clean_up(voice, &hinted).await;
    Ok(Captured {
        raw: hinted,
        cleaned,
    })
}

/// What a conversation turn produced: what was heard, and where the answer will appear.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Conversed {
    /// The transcript, so the window can show what was heard without waiting for the answer.
    pub text: String,
    /// `None` when the message was queued behind a turn already in flight.
    pub turn_id: Option<i64>,
    pub queued: bool,
}

/// One turn of conversation: transcribe, hand to the chat, and say where the answer will be.
///
/// Deliberately no cleanup (the agent reads it, and cleanup dominates latency), no row in
/// `voice_captures` (the turn is already a chat message and a `runs` row; the table's CHECK
/// constraint enforces this), and no opinion about who answers: `send_or_queue` routes by the
/// chat's `answered_by`, as for a typed message.
pub async fn converse(
    state: &AppState,
    chat_id: &str,
    audio: &[u8],
    extension: &str,
    duration: Duration,
) -> Result<Conversed, CaptureError> {
    if chat_id.trim().is_empty() {
        return Err(CaptureError::NoChat);
    }
    let text = heard(&state.voice, audio, extension, duration).await?;

    // `send_or_queue`, not `send_message`: hands-free speech arrives while the last answer is still
    // being spoken, and refusing it would drop every second utterance.
    // The assistant lives above this crate, so the turn starts through the hook the daemon installs.
    let Some(turns) = crate::assistant_types::turns(state) else {
        return Err(CaptureError::Refused(
            crate::assistant_types::NOT_WIRED.to_string(),
        ));
    };
    match turns
        .send_or_queue(
            state,
            chat_id,
            &text,
            &[],
            crate::assistant_types::Origin::Voice,
        )
        .await
    {
        Ok(crate::assistant_types::Sent::Turn(turn_id)) => Ok(Conversed {
            text,
            turn_id: Some(turn_id),
            queued: false,
        }),
        Ok(crate::assistant_types::Sent::Queued) => Ok(Conversed {
            text,
            turn_id: None,
            queued: true,
        }),
        Err(refusal) => Err(CaptureError::Refused(refusal)),
    }
}

#[derive(serde::Serialize)]
pub struct SegmentTranscribed {
    /// Already stripped of the control word — the shell joins what it is given and never edits it.
    pub text: String,
    pub verdict: Verdict,
}

/// One segment of a turn somebody has not finished: transcribed, judged, and delivered nowhere.
pub async fn segment(
    state: &AppState,
    wav: &[u8],
    extension: &str,
    duration: Duration,
) -> Result<SegmentTranscribed, CaptureError> {
    let text = heard(&state.voice, wav, extension, duration).await?;
    let verdict = segment_verdict(
        &text,
        &state.voice.closing_words,
        &state.voice.discard_phrase,
        &state.voice.confirm_words,
    );
    let text = strip_control_tail(&text, &state.voice.closing_words);
    Ok(SegmentTranscribed { text, verdict })
}

/// What a sentence still being spoken sounds like so far.
///
/// A struct rather than a bare string, so the wire shape matches every other answer here.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Drafted {
    pub text: String,
}

/// One revision of a sentence in flight: transcribed, and nothing else at all.
///
/// Skips everything the other kinds do after `heard` (cleanup, row, verdict, control word, chat),
/// since this audio is transcribed again moments later. Hints still apply, as they run in `heard`.
pub async fn draft(
    voice: &VoiceRuntime,
    wav: &[u8],
    extension: &str,
    duration: Duration,
) -> Result<Drafted, CaptureError> {
    Ok(Drafted {
        text: heard(voice, wav, extension, duration).await?,
    })
}

#[derive(Deserialize)]
pub struct CaptureQuery {
    pub kind: Kind,
    pub duration_ms: u64,
    /// Which container the body is in, as a bare extension. Absent means WAV.
    ///
    /// Resolved through `transcribe::extension_for`, which answers from an allowlist rather than
    /// echoing this string — the value names a file this process creates.
    pub format: Option<String>,
    /// Which conversation a `kind=conversation` recording belongs to; required there, ignored otherwise.
    pub chat_id: Option<String>,
}

#[derive(Serialize)]
pub struct CaptureResponse {
    pub id: i64,
    pub text: String,
    pub state: CleanupState,
}

/// `POST /voice/capture` — WAV bytes in, cleaned text out.
///
/// The body is raw `application/octet-stream`; base64 in JSON would inflate every recording by a third.
pub async fn post_capture(
    State(state): State<AppState>,
    Query(query): Query<CaptureQuery>,
    wav: Bytes,
) -> impl IntoResponse {
    let duration = Duration::from_millis(query.duration_ms);
    // Refused rather than treated as WAV: Opus in a file named `.wav` fails like a broken recording.
    let Some(extension) = crate::transcribe::extension_for(query.format.as_deref()) else {
        return (
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported audio format; send wav, ogg, oga, opus, mp3, m4a, flac or webm",
        )
            .into_response();
    };
    // A conversation turn shares only the transcriber: no cleanup, no row, an answer instead of a
    // paste. Cancellable like a dictation; once `send_or_queue` returns, the turn is its own task.
    if query.kind == Kind::Conversation {
        return match converse(
            &state,
            query.chat_id.as_deref().unwrap_or_default(),
            &wav,
            extension,
            duration,
        )
        .await
        {
            Ok(conversed) => axum::Json(conversed).into_response(),
            Err(error) => capture_error(error).into_response(),
        };
    }
    // A segment is judged and returned without cleanup, storage or delivery; cancellable.
    if query.kind == Kind::Segment {
        return match segment(&state, &wav, extension, duration).await {
            Ok(transcribed) => axum::Json(transcribed).into_response(),
            Err(error) => capture_error(error).into_response(),
        };
    }
    // A draft is transcribed and returned untouched. Cancellable: the shell abandons a revision as
    // soon as the next is worth asking for.
    if query.kind == Kind::Draft {
        return match draft(&state.voice, &wav, extension, duration).await {
            Ok(drafted) => axum::Json(drafted).into_response(),
            Err(error) => capture_error(error).into_response(),
        };
    }

    let work = capture_and_record(
        state.pool.clone(),
        state.voice.clone(),
        query.kind,
        wav,
        extension,
        duration,
    );

    // A memo happened once and the audio is already deleted, so a client going away must not drop
    // it: it runs in its own task and finishes. A dictation dies with its request.
    let outcome = match query.kind {
        Kind::Memo => match crate::door::uncancellable(work).await {
            Ok(outcome) => outcome,
            Err(status) => return status.into_response(),
        },
        // Conversation, segment and draft returned above, so only a dictation reaches here. The arms
        // are explicit so a new kind is a compile error, not an unchosen cancellation policy.
        Kind::Dictation | Kind::Conversation | Kind::Segment | Kind::Draft => work.await,
    };

    match outcome {
        Ok(response) => axum::Json(response).into_response(),
        Err(error) => capture_error(error).into_response(),
    }
}

/// One capture failure as a status code, so both paths through `post_capture` answer identically.
fn capture_error(error: CaptureError) -> axum::response::Response {
    match error {
        // Not an error: the capability does not exist on this machine, and saying so beats a silent hotkey.
        CaptureError::NotConfigured => (
            StatusCode::SERVICE_UNAVAILABLE,
            "no transcriber is configured; voice is off",
        )
            .into_response(),
        CaptureError::TooLong => (
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("a capture may not exceed {MAX_CAPTURE_SECONDS}s"),
        )
            .into_response(),
        CaptureError::Transcription(error) => {
            tracing::warn!(%error, "voice: transcription failed");
            (StatusCode::BAD_GATEWAY, "the transcriber failed").into_response()
        }
        CaptureError::NothingHeard => (StatusCode::NO_CONTENT, "nothing was heard").into_response(),
        CaptureError::NoChat => (
            StatusCode::BAD_REQUEST,
            "a conversation turn must name a chat_id",
        )
            .into_response(),
        // Passed through verbatim: `assistant.rs` writes these sentences for a person to read.
        CaptureError::Refused(refusal) => (StatusCode::CONFLICT, refusal).into_response(),
    }
}

/// One capture from end to end -- transcribe, clean, persist -- as a single OWNED future.
///
/// Owned, not borrowing `AppState`, because `http::uncancellable` needs `'static`. `TempAudio` is
/// built inside `transcribe`, so the audio guard lives with the work, not with the connection.
async fn capture_and_record(
    pool: sqlx::SqlitePool,
    voice: Arc<VoiceRuntime>,
    kind: Kind,
    audio: Bytes,
    extension: &'static str,
    duration: Duration,
) -> Result<CaptureResponse, CaptureError> {
    let captured = capture(&voice, &audio, extension, duration).await?;
    let id = match record(
        &pool,
        kind,
        duration,
        &captured.raw,
        &captured.cleaned,
        voice.cleanup_model.as_deref(),
    )
    .await
    {
        Ok(id) => {
            // §7.1: a memo is a document and gets a feed line; a dictation is typing and gets none.
            // The line names the row and never carries the words.
            if kind == Kind::Memo {
                let summary = format!("voice memo #{id} recorded ({}s)", duration.as_secs());
                if let Err(error) =
                    crate::feed::append(&pool, None, "voice.memo", &summary, None, None).await
                {
                    tracing::warn!(%error, "voice: could not add the memo to the feed");
                }
            }
            id
        }
        Err(error) => {
            tracing::warn!(%error, "voice: could not record the capture");
            // Losing the row is not worth losing the dictation; `id: 0` says no row exists.
            0
        }
    };
    Ok(CaptureResponse {
        id,
        text: captured.cleaned.text,
        state: captured.cleaned.state,
    })
}

pub async fn list_memos(State(state): State<AppState>) -> impl IntoResponse {
    match list(&state.pool, Kind::Memo).await {
        Ok(memos) => axum::Json(memos).into_response(),
        Err(error) => db_error(error),
    }
}

/// `GET /voice/dictations` — the corpus the cleanup prompt gets tuned against; read by hand, not by the shell.
pub async fn list_dictations(State(state): State<AppState>) -> impl IntoResponse {
    match list(&state.pool, Kind::Dictation).await {
        Ok(dictations) => axum::Json(dictations).into_response(),
        Err(error) => db_error(error),
    }
}

pub async fn get_memo(State(state): State<AppState>, Path(id): Path<i64>) -> impl IntoResponse {
    match get(&state.pool, Kind::Memo, id).await {
        Ok(Some(memo)) => axum::Json(memo).into_response(),
        // A dictation's id is "no such memo": both kinds share one id sequence.
        Ok(None) => (StatusCode::NOT_FOUND, "no such memo").into_response(),
        Err(error) => db_error(error),
    }
}

pub async fn delete_memo(State(state): State<AppState>, Path(id): Path<i64>) -> impl IntoResponse {
    match delete(&state.pool, Kind::Memo, id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => (StatusCode::NOT_FOUND, "no such memo").into_response(),
        Err(error) => db_error(error),
    }
}

#[derive(Serialize)]
pub struct VoiceConfigView {
    pub armed: bool,
    pub hints: Vec<String>,
    pub cleanup_prompt: String,
    pub cleanup_model: Option<String>,
    pub retain_dictations_days: u8,
    /// The chords the shell must register; reported here because the shell may not read `~/.nucleos/voice.yaml`.
    pub hotkey: String,
    pub memo_hotkey: String,
    pub conversation_hotkey: String,
    /// Opens the Brain capture box; a chord of its own because it neither records nor talks.
    pub capture_hotkey: String,
    /// Whether an answer can be SPOKEN. Separate from `armed`: `speaks: false` means the conversation
    /// happens and is read instead of heard.
    pub speaks: bool,
    /// The shell reads this rather than defining its own, so the two cannot disagree.
    pub max_capture_seconds: u64,
    pub max_body_bytes: usize,
}

/// `GET /voice/config` — what is in force, for a shell that displays it and does not own it.
pub async fn get_config(State(state): State<AppState>) -> impl IntoResponse {
    axum::Json(VoiceConfigView {
        armed: state.voice.armed,
        hints: state.voice.hints.clone(),
        cleanup_prompt: state.voice.cleanup_prompt.clone(),
        cleanup_model: state.voice.cleanup_model.clone(),
        retain_dictations_days: state.voice.retain_dictations_days,
        hotkey: state.voice.hotkey.clone(),
        memo_hotkey: state.voice.memo_hotkey.clone(),
        conversation_hotkey: state.voice.conversation_hotkey.clone(),
        capture_hotkey: state.voice.capture_hotkey.clone(),
        speaks: state.voice.speaker.is_some(),
        max_capture_seconds: MAX_CAPTURE_SECONDS,
        max_body_bytes: max_body_bytes(),
    })
}

fn db_error(error: sqlx::Error) -> axum::response::Response {
    tracing::warn!(%error, "voice: database read failed");
    (StatusCode::INTERNAL_SERVER_ERROR, "database error").into_response()
}

/// The answer `turn_id` has produced so far, and whether more can still arrive.
///
/// `runs::read_tail` returns `Some` exactly while the run is registered in THIS daemon; once it ends
/// the tail disappears and the durable `runs` row is the truth.
///
/// - Turns `spawn_local_turn` drives (local and hosted) write `stdout` as the plain answer and
///   stream nothing, so everything arrives at once; `speakable` is therefore a pure function of the
///   text. `answered_by_a_local_agent_loop` is the one place that knows these `answered_by` values.
/// - A CLI turn streams JSONL into the tail and `stdout`, so the text comes back via `extract_reply`.
async fn answer_so_far(state: &AppState, turn_id: i64) -> Option<(String, bool)> {
    // A turn that stores its answer as two fields speaks `voice_speech` and nothing else; `detail`
    // is never read on this path (see `voice_turn`). Checked before the tail, which would otherwise
    // stream the raw, undivided text.
    if let Some(stored) = synthetic::stored_speech(&state.pool, turn_id).await {
        return Some(stored);
    }
    if let Some(stream) = crate::execution::runs::read_tail(&state.run_tails, turn_id, 0) {
        return Some((
            crate::execution::runner::live_from_stream(&stream).text,
            false,
        ));
    }

    let (status, output) =
        crate::execution::runs::run_output::get_with_status(&state.pool, turn_id)
            .await
            .ok()??;
    let answered_by: Option<String> =
        sqlx::query_scalar("SELECT answered_by FROM runs WHERE id = ?")
            .bind(turn_id)
            .fetch_optional(&state.pool)
            .await
            .ok()??;
    let stdout = output.stdout.unwrap_or_default();
    let text = if answered_by
        .as_deref()
        .is_some_and(crate::assistant_types::answered_by_a_local_agent_loop)
    {
        stdout
    } else {
        crate::execution::runner::extract_reply(&stdout).unwrap_or_default()
    };
    // Anything not `running` is over, however it ended; this stops the window polling a dead turn.
    Some((text, status != "running"))
}

/// `GET /voice/turns/{turn_id}/speech/{index}` — one unit of the answer, as WAV.
///
/// Pull-driven and stateless, so barge-in simply stops the next request and nothing is synthesised
/// for interrupted speech. **200** plays it and asks for the next, **204** waits and asks again,
/// **404** stops asking; "not yet" and "no more" must stay distinct or a client polls forever.
///
/// Not restricted to conversation turns; each request synthesises at most `MAX_SPEAK_CHARS`.
pub async fn get_turn_speech(
    State(state): State<AppState>,
    Path((turn_id, index)): Path<(i64, usize)>,
) -> impl IntoResponse {
    let Some(speaker) = state.voice.speaker.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "no speaker is configured; the answer will have to be read",
        )
            .into_response();
    };
    let Some((text, finished)) = answer_so_far(&state, turn_id).await else {
        return (StatusCode::NOT_FOUND, "no such turn").into_response();
    };

    let units = crate::integrations::speak::speakable(&text, finished);
    let Some(unit) = units.get(index) else {
        return if finished {
            (StatusCode::NOT_FOUND, "no further speech").into_response()
        } else {
            // Not an error: this is every poll of a turn that is still thinking.
            StatusCode::NO_CONTENT.into_response()
        };
    };

    match speaker.speak(unit).await {
        Ok(audio) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "audio/wav")],
            audio,
        )
            .into_response(),
        Err(error) => {
            tracing::warn!(%error, turn_id, index, "voice: synthesis failed");
            (StatusCode::BAD_GATEWAY, "the speaker failed").into_response()
        }
    }
}

/// Builds the speaker a configured command implies, or `None` when nothing can be said out loud.
///
/// The twin of `transcriber_for`, gated on `speaks()` rather than `armed()`: a machine with STT and
/// no TTS still has a conversation that answers in writing.
pub fn speaker_for(
    config: &crate::config::VoiceConfig,
) -> Option<Arc<dyn crate::integrations::speak::Speaker>> {
    if !config.speaks() {
        return None;
    }
    let url = config.tts_url.trim();
    if url.is_empty() {
        return Some(Arc::new(crate::integrations::speak::CommandSpeaker::new(
            config.tts_command.clone(),
        )));
    }
    // Both keys set is not an error (the URL wins), but an ignored config line must say so.
    if !config.tts_command.trim().is_empty() {
        tracing::warn!(
            "voice: both tts_url and tts_command are set; using tts_url, which is roughly ten times faster per sentence"
        );
    }
    Some(Arc::new(crate::integrations::speak::HttpSpeaker::new(
        url.to_string(),
    )))
}

/// Builds the transcriber the configuration implies, or `None` when voice is off.
///
/// Shaped like `speaker_for`: with both keys set the URL wins and the log says so.
pub fn transcriber_for(
    config: &crate::config::VoiceConfig,
) -> Option<Arc<dyn crate::transcribe::Transcriber>> {
    if !config.armed() {
        return None;
    }
    // §6, the first of the two places hints apply: the engine's initial prompt, biasing the decoding.
    // `apply_hints` is the second.
    let prompt = config
        .hints
        .iter()
        .map(|hint| hint.trim())
        .filter(|hint| !hint.is_empty())
        .collect::<Vec<_>>()
        .join(", ");
    let url = config.stt_url.trim();
    if url.is_empty() {
        return Some(Arc::new(
            crate::transcribe::CommandTranscriber::new(config.stt_command.clone())
                .with_prompt(prompt),
        ));
    }
    if !config.stt_command.trim().is_empty() {
        tracing::warn!(
            "voice: both stt_url and stt_command are set; using stt_url, which is roughly six times faster per clip and thirteen on a short one"
        );
    }
    Some(Arc::new(
        crate::transcribe::HttpTranscriber::new(url.to_string()).with_prompt(prompt),
    ))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    async fn pool() -> sqlx::SqlitePool {
        crate::testdb::fresh_pool().await
    }

    fn hints() -> Vec<String> {
        vec!["núcleo".to_string(), "NucleOS".to_string()]
    }

    #[test]
    fn the_defaults_name_the_three_control_words() {
        let config = crate::config::VoiceConfig::default();
        assert_eq!(config.closing_words, vec!["câmbio".to_string()]);
        assert_eq!(config.discard_phrase, "risca isso");
        assert_eq!(config.confirm_words, vec!["sim".to_string()]);
    }

    #[test]
    fn a_configured_closing_word_reaches_the_runtime() {
        // `from_config` ends with `..Self::default()`, so a forgotten field compiles clean and leaves
        // the config key inert.
        let config = crate::config::VoiceConfig {
            closing_words: vec!["terminado".to_string()],
            ..crate::config::VoiceConfig::default()
        };
        let runtime = VoiceRuntime::from_config(&config, None);
        assert_eq!(runtime.closing_words, vec!["terminado".to_string()]);
    }

    #[test]
    fn the_control_fold_trims_a_transcribers_full_stop() {
        assert_eq!(fold_control("Câmbio."), "cambio");
        assert_eq!(fold_control("câmbio!"), "cambio");
        assert_eq!(fold_control("câmbio…"), "cambio");
        assert_eq!(fold_control("cambio"), "cambio");
        // A near miss stays a near miss — trimming must never create a match.
        assert_ne!(fold_control("câmbios"), "cambio");
        assert_ne!(fold_control("cambial"), "cambio");
    }

    #[test]
    fn a_control_word_matches_only_as_the_last_token() {
        let closing = vec!["câmbio".to_string()];
        let discard = "risca isso";
        let confirm = vec!["sim".to_string()];
        let v = |s: &str| segment_verdict(s, &closing, discard, &confirm);

        assert_eq!(v("está feito Câmbio."), Verdict::Closes);
        assert_eq!(v("cambio"), Verdict::Closes);
        assert_eq!(v("não, risca isso"), Verdict::Discards);
        assert_eq!(v("sim"), Verdict::Confirms);

        // Morphology, and the word anywhere but last.
        assert_eq!(v("os câmbios subiram"), Verdict::Continues);
        assert_eq!(v("é cambial"), Verdict::Continues);
        assert_eq!(v("eu disse-lhe câmbio e ele desligou"), Verdict::Continues);
        // Half the discard phrase is not the discard phrase.
        assert_eq!(v("risca"), Verdict::Continues);
        assert_eq!(v("isso"), Verdict::Continues);
        assert_eq!(v(""), Verdict::Continues);
    }

    #[test]
    fn the_closing_word_never_reaches_the_delivered_text() {
        let closing = vec!["câmbio".to_string()];
        assert_eq!(
            strip_control_tail("está feito Câmbio.", &closing),
            "está feito"
        );
        // Nothing to strip: the text is returned whole rather than losing its last word.
        assert_eq!(strip_control_tail("está feito", &closing), "está feito");
        // A segment that was only the word delivers nothing of its own.
        assert_eq!(strip_control_tail("câmbio", &closing), "");
    }

    #[test]
    fn the_hint_fold_is_untouched_so_a_hint_with_punctuation_stays_inert() {
        // `C#` folds to `c#`, which no alphanumeric word from `apply_hints` can equal. If this ever
        // becomes "c", every standalone "c" in every dictation is rewritten to `C#`.
        assert_eq!(fold_for_hint("C#"), "c#");
        assert_eq!(fold_for_hint("Node.js"), "node.js");
        assert_eq!(fold_for_hint("NÚCLEO"), "nucleo");
    }

    /// Hints must not rewrite the inside of unrelated words.
    ///
    /// "nucleoside" contains "nucleo", so a substring replacement would corrupt it.
    #[test]
    fn hints_match_on_word_boundaries_only() {
        // An ASCII case-insensitive comparison would miss this: the transcriber drops the accent.
        let fixed = apply_hints("the nucleo owns the db", &hints());
        assert_eq!(fixed, "the núcleo owns the db");

        let untouched = apply_hints("a nucleoside is unrelated", &hints());
        assert_eq!(untouched, "a nucleoside is unrelated");

        // Case-insensitive match, canonical spelling out; punctuation survives.
        assert_eq!(apply_hints("nucleos, then.", &hints()), "NucleOS, then.");

        // Already correct text is left exactly as it is, accents and all.
        assert_eq!(
            apply_hints("the núcleo owns the db", &hints()),
            "the núcleo owns the db"
        );
    }

    /// The body ceiling and the duration cap have to be one decision.
    ///
    /// The same number in two units; a mismatch would 413 the long memos.
    #[test]
    fn body_limit_agrees_with_max_duration() {
        let pcm = MAX_CAPTURE_SECONDS * SAMPLE_RATE * BYTES_PER_SAMPLE;
        assert!(
            max_body_bytes() as u64 >= pcm,
            "the ceiling must hold the PCM"
        );
        assert!(
            (max_body_bytes() as u64) < pcm * 2,
            "a ceiling this loose is not a ceiling"
        );
        // The reason the constant exists at all: axum's untuned default would reject a long memo.
        assert!(max_body_bytes() > 2 * 1024 * 1024);
    }

    /// A cleanup that lost a chunk is rejected, and the raw transcript wins.
    #[test]
    fn shrunken_cleanup_is_rejected() {
        let raw = "one. two. three. four. five. six. seven. eight. nine. ten.";

        assert!(!accept_cleanup(raw, "one. two."));
        assert!(!accept_cleanup(raw, "   "));
        // Removing filler legitimately shortens things a little, and must still be accepted.
        assert!(accept_cleanup(
            raw,
            "One. Two. Three. Four. Five. Six. Seven. Eight. Nine."
        ));
    }

    /// Sentences are never cut in half, even when that means an over-long chunk.
    #[test]
    fn chunks_break_on_sentences_not_mid_thought() {
        let chunks = chunk_transcript("aaaa. bbbb. cccc.", 10);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(
                chunk.trim_end().ends_with('.'),
                "cut mid-sentence: {chunk:?}"
            );
        }
    }

    /// The budget is a ceiling even when the transcript offers nowhere good to cut.
    ///
    /// Greedy decoding under-produces punctuation, so a wall of words with no full stop must still be
    /// split rather than overflow the context.
    #[test]
    fn an_unpunctuated_wall_of_words_is_still_cut_to_the_budget() {
        let wall = "palavra ".repeat(50);
        let chunks = chunk_transcript(&wall, 20);
        assert!(chunks.len() > 1, "an unpunctuated wall must still be split");
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 20, "over budget: {chunk:?}");
        }
        assert_eq!(chunks.concat(), wall, "cutting lost or duplicated text");
    }

    #[test]
    fn a_run_with_no_space_is_cut_without_splitting_a_character() {
        // Multibyte characters: byte arithmetic would panic, hence `char_indices`.
        let run = "ação".repeat(10);
        let chunks = chunk_transcript(&run, 7);
        assert!(chunks.len() > 1);
        for chunk in &chunks {
            assert!(chunk.chars().count() <= 7, "over budget: {chunk:?}");
        }
        assert_eq!(chunks.concat(), run);
    }

    #[test]
    fn a_zero_budget_terminates_instead_of_hanging() {
        // A zero budget has no legal cut; the loop must still end.
        assert_eq!(chunk_transcript("abc", 0).concat(), "abc");
    }

    /// An unreachable cleanup model yields the raw transcript, FLAGGED raw.
    ///
    /// Returning the raw text as though it were cleaned would make an outage look like bad cleanup.
    #[tokio::test]
    async fn unreachable_cleanup_returns_raw_flagged_raw() {
        let voice = VoiceRuntime {
            cleanup_model: Some("qwen3.5:4b".to_string()),
            // Port 1 on loopback: nothing listens, so this is a connection refusal, not a timeout.
            ollama_base_url: "http://127.0.0.1:1".to_string(),
            ..VoiceRuntime::default()
        };

        let cleaned = clean_up(&voice, "the nucleo owns the db").await;

        assert_eq!(cleaned.state, CleanupState::Raw);
        assert_eq!(cleaned.text, "the nucleo owns the db");
    }

    /// Cleanup sends the one shared `num_ctx`, so Ollama does not reload the model when a memo is
    /// cleaned between two other local calls.
    #[tokio::test]
    async fn cleanup_request_carries_the_shared_num_ctx() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<serde_json::Value>::new()));
        let recorder = seen.clone();
        let app = axum::Router::new().fallback(axum::routing::post(
            move |axum::Json(body): axum::Json<serde_json::Value>| {
                let recorder = recorder.clone();
                async move {
                    recorder.lock().unwrap().push(body);
                    axum::Json(serde_json::json!({
                        "message": {"role": "assistant", "content": "the nucleo owns the db"},
                        "done": true
                    }))
                }
            },
        ));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let voice = VoiceRuntime {
            cleanup_model: Some("qwen3.5:4b".to_string()),
            ollama_base_url: format!("http://{address}"),
            ..VoiceRuntime::default()
        };

        clean_up(&voice, "the nucleo owns the db").await;

        let body = seen
            .lock()
            .unwrap()
            .first()
            .cloned()
            .expect("cleanup posted a chat request");
        assert_eq!(
            body["options"]["num_ctx"].as_u64(),
            Some(crate::models::local_ctx::local_num_ctx() as u64)
        );
        assert_eq!(body["options"]["num_ctx"].as_u64(), Some(8192));
        // Cleanup is prose: no grammar, which belongs to triage, and no thinking.
        assert!(body.get("format").is_none_or(serde_json::Value::is_null));
        assert_eq!(body["think"].as_bool(), Some(false));
    }

    /// With no model configured, cleanup is skipped rather than attempted — and still says `Raw`.
    #[tokio::test]
    async fn unarmed_cleanup_is_raw_not_an_error() {
        let cleaned = clean_up(&VoiceRuntime::default(), "plain words").await;

        assert_eq!(cleaned.state, CleanupState::Raw);
        assert_eq!(cleaned.text, "plain words");
    }

    /// The migration exists and both kinds round-trip through it.
    #[tokio::test]
    async fn migration_creates_voice_captures() {
        let pool = pool().await;

        let cleaned = Cleaned {
            text: "The núcleo owns the DB.".to_string(),
            state: CleanupState::Cleaned,
        };
        let id = record(
            &pool,
            Kind::Memo,
            Duration::from_secs(90),
            "the nucleo owns the db",
            &cleaned,
            Some("qwen3.5:4b"),
        )
        .await
        .unwrap();

        let stored = get(&pool, Kind::Memo, id)
            .await
            .unwrap()
            .expect("the memo was recorded");
        assert_eq!(stored.kind, "memo");
        assert_eq!(stored.cleanup_state, "cleaned");
        assert_eq!(
            stored.clean_text.as_deref(),
            Some("The núcleo owns the DB.")
        );
        assert_eq!(stored.duration_ms, 90_000);

        assert_eq!(list(&pool, Kind::Memo).await.unwrap().len(), 1);
        assert!(list(&pool, Kind::Dictation).await.unwrap().is_empty());
        assert!(delete(&pool, Kind::Memo, id).await.unwrap());
        assert!(!delete(&pool, Kind::Memo, id).await.unwrap());
    }

    /// A raw or shrunk capture stores no cleaned text, so the two can never disagree.
    #[tokio::test]
    async fn a_raw_capture_stores_no_clean_text() {
        let pool = pool().await;

        let id = record(
            &pool,
            Kind::Dictation,
            Duration::from_secs(3),
            "as spoken",
            &Cleaned {
                text: "as spoken".to_string(),
                state: CleanupState::Raw,
            },
            None,
        )
        .await
        .unwrap();

        let stored = get(&pool, Kind::Dictation, id).await.unwrap().unwrap();
        assert_eq!(stored.cleanup_state, "raw");
        assert_eq!(stored.clean_text, None);
        assert_eq!(stored.raw_text, "as spoken");
    }

    /// Retention removes expired dictations and leaves memos alone, however old they are.
    #[tokio::test]
    async fn prune_removes_dictations_past_retention() {
        let pool = pool().await;
        let long_ago = (chrono::Utc::now() - chrono::Duration::days(30)).to_rfc3339();

        for kind in ["dictation", "memo"] {
            sqlx::query(
                "INSERT INTO voice_captures \
                 (kind, created_at, duration_ms, raw_text, clean_text, cleanup_state, model) \
                 VALUES (?, ?, 1000, 'old words', NULL, 'raw', NULL)",
            )
            .bind(kind)
            .bind(&long_ago)
            .execute(&pool)
            .await
            .unwrap();
        }
        // A dictation from just now must survive the same sweep.
        record(
            &pool,
            Kind::Dictation,
            Duration::from_secs(1),
            "fresh words",
            &Cleaned {
                text: "fresh words".to_string(),
                state: CleanupState::Raw,
            },
            None,
        )
        .await
        .unwrap();

        assert_eq!(prune(&pool, 7).await.unwrap(), 1);

        let dictations = list(&pool, Kind::Dictation).await.unwrap();
        assert_eq!(dictations.len(), 1);
        assert_eq!(dictations[0].raw_text, "fresh words");
        assert_eq!(
            list(&pool, Kind::Memo).await.unwrap().len(),
            1,
            "a memo is a document somebody asked to keep; retention must not touch it"
        );
    }

    fn voice_with(transcriber: crate::transcribe::FakeTranscriber) -> VoiceRuntime {
        VoiceRuntime {
            armed: true,
            hints: hints(),
            transcriber: Some(Arc::new(transcriber)),
            ..VoiceRuntime::default()
        }
    }

    /// The end-to-end domain path, with no engine and no router.
    ///
    /// Pins that hints apply to the RAW transcript and `raw` keeps that hinted text, not the cleaned text.
    #[tokio::test]
    async fn a_capture_applies_hints_and_keeps_the_raw_transcript() {
        let voice = voice_with(crate::transcribe::FakeTranscriber::returning(
            "the nucleo owns the db",
        ));

        let captured = capture(&voice, b"RIFF", "wav", Duration::from_secs(4))
            .await
            .expect("a configured transcriber produces a capture");

        assert_eq!(captured.raw, "the núcleo owns the db");
        // No cleanup model is configured, so the text is delivered raw and SAYS so.
        assert_eq!(captured.cleaned.state, CleanupState::Raw);
        assert_eq!(captured.cleaned.text, "the núcleo owns the db");
    }

    /// A memo leaves one feed line and a dictation none. A dictation also creates no run, so it has
    /// nothing to charge a budget or a WIP slot with and nothing for the kill switch to stop.
    #[tokio::test]
    async fn only_a_memo_reaches_the_feed_and_a_dictation_creates_no_run() {
        let pool = pool().await;
        let voice = Arc::new(voice_with(crate::transcribe::FakeTranscriber::returning(
            "buy milk",
        )));
        let count = |sql: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, i64>(sql)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        let take = |kind| {
            capture_and_record(
                pool.clone(),
                voice.clone(),
                kind,
                Bytes::from_static(b"RIFF"),
                "wav",
                Duration::from_secs(4),
            )
        };

        take(Kind::Dictation).await.expect("dictation");
        // Spend and WIP are both read off `runs`, so no run is no charge and no slot.
        assert_eq!(count("SELECT COUNT(*) FROM runs").await, 0);
        assert_eq!(count("SELECT COUNT(*) FROM feed").await, 0);
        assert_eq!(count("SELECT COUNT(*) FROM proposals").await, 0);
        assert_eq!(count("SELECT COUNT(*) FROM attention_heartbeats").await, 0);
        assert_eq!(count("SELECT COUNT(*) FROM scoped_kill_switches").await, 0);

        let memo = take(Kind::Memo).await.expect("memo");
        let rows = crate::feed::list_feed(&pool, None, 10).await.unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].kind, "voice.memo");
        assert!(rows[0].summary.contains(&format!("#{}", memo.id)));
        assert!(!rows[0].summary.contains("milk"));
    }

    /// The first of the two places hints apply, for both engines: the initial prompt.
    #[tokio::test]
    async fn configured_hints_reach_the_engine_as_its_initial_prompt() {
        let command = crate::config::VoiceConfig {
            enabled: true,
            stt_command: "echo".to_string(),
            hints: hints(),
            ..crate::config::VoiceConfig::default()
        };
        let echoed = transcriber_for(&command)
            .expect("armed")
            .transcribe(b"RIFF", "wav", Duration::from_secs(1))
            .await
            .expect("echo prints its arguments");
        assert!(echoed.contains("--prompt"), "got {echoed:?}");
        assert!(echoed.contains("NucleOS"), "got {echoed:?}");
        assert!(echoed.ends_with(".wav"), "the path stays last: {echoed:?}");

        let seen = Arc::new(std::sync::Mutex::new(String::new()));
        let recorder = seen.clone();
        let app = axum::Router::new().fallback(axum::routing::post(move |body: Bytes| {
            let recorder = recorder.clone();
            async move {
                *recorder.lock().unwrap() = String::from_utf8_lossy(&body).into_owned();
                "heard"
            }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let _server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let resident = crate::config::VoiceConfig {
            stt_url: format!("http://{address}"),
            ..command
        };
        transcriber_for(&resident)
            .expect("armed")
            .transcribe(b"RIFF", "wav", Duration::from_secs(1))
            .await
            .expect("the stub answers");
        let body = seen.lock().unwrap().clone();
        assert!(body.contains("name=\"prompt\""), "got {body:?}");
        assert!(body.contains("núcleo, NucleOS"), "got {body:?}");
    }

    #[test]
    fn the_default_cleanup_prompt_forbids_all_four_things() {
        let prompt = crate::config::VoiceConfig::default().cleanup_prompt;
        for prohibition in [
            "Do NOT add any information",
            "Do NOT change the meaning",
            "Do NOT translate",
            "you are an editor, not a reader",
        ] {
            assert!(prompt.contains(prohibition), "missing: {prohibition}");
        }
    }

    /// Silence is reported, never returned as an empty transcript.
    ///
    /// An empty paste is indistinguishable from a broken feature.
    #[tokio::test]
    async fn silence_is_reported_not_pasted() {
        let voice = voice_with(crate::transcribe::FakeTranscriber::returning("   \n  "));

        assert_eq!(
            capture(&voice, b"RIFF", "wav", Duration::from_secs(4)).await,
            Err(CaptureError::NothingHeard)
        );
    }

    /// A failing engine is a distinct outcome from silence and from being unconfigured.
    #[tokio::test]
    async fn a_failing_transcriber_is_its_own_outcome() {
        let voice = voice_with(crate::transcribe::FakeTranscriber::failing(
            std::io::ErrorKind::TimedOut,
            "gave up",
        ));

        assert!(matches!(
            capture(&voice, b"RIFF", "wav", Duration::from_secs(4)).await,
            Err(CaptureError::Transcription(_))
        ));

        // Unconfigured is NOT a failure: the capability simply does not exist here.
        assert_eq!(
            capture(
                &VoiceRuntime::default(),
                b"RIFF",
                "wav",
                Duration::from_secs(4)
            )
            .await,
            Err(CaptureError::NotConfigured)
        );
    }

    /// An over-long recording is refused before the engine is asked to do anything.
    ///
    /// Checked against the transcriber's call count: nothing may be spawned.
    #[tokio::test]
    async fn an_over_long_capture_never_reaches_the_engine() {
        let transcriber = Arc::new(crate::transcribe::FakeTranscriber::returning("unreachable"));
        let voice = VoiceRuntime {
            armed: true,
            transcriber: Some(transcriber.clone()),
            ..VoiceRuntime::default()
        };

        let too_long = Duration::from_secs(MAX_CAPTURE_SECONDS + 1);
        assert_eq!(
            capture(&voice, b"RIFF", "wav", too_long).await,
            Err(CaptureError::TooLong)
        );
        assert_eq!(transcriber.calls(), 0);
    }

    /// A configured command produces a transcriber; an unconfigured one produces nothing at all.
    #[test]
    fn a_transcriber_exists_only_when_configured() {
        assert!(transcriber_for(&crate::config::VoiceConfig::default()).is_none());

        let armed = crate::config::VoiceConfig {
            enabled: true,
            stt_command: "whisper-cli -m model.bin".to_string(),
            ..crate::config::VoiceConfig::default()
        };
        assert!(transcriber_for(&armed).is_some());
    }

    /// A memo whose client disconnects is still recorded; an abandoned dictation leaves nothing.
    ///
    /// Abandonment is `timeout` dropping the future, as a disconnecting client does. Dropping the
    /// memo's JoinHandle only detaches its task, which is what `uncancellable` buys.
    #[tokio::test]
    async fn a_memo_survives_the_client_disconnecting_and_a_dictation_does_not() {
        let pool = pool().await;
        let slow = || {
            Arc::new(crate::transcribe::FakeTranscriber::returning_slowly(
                "gravado em voz alta",
                Duration::from_millis(150),
            )) as Arc<dyn crate::transcribe::Transcriber>
        };
        let runtime = |transcriber| {
            Arc::new(VoiceRuntime {
                armed: true,
                transcriber: Some(transcriber),
                ..VoiceRuntime::default()
            })
        };
        // 20ms against a 150ms transcriber: the drop lands inside transcription, not after it.
        let abandon = Duration::from_millis(20);

        let memo = capture_and_record(
            pool.clone(),
            runtime(slow()),
            Kind::Memo,
            Bytes::from_static(b"wav"),
            "wav",
            Duration::from_secs(3),
        );
        assert!(
            tokio::time::timeout(abandon, crate::door::uncancellable(memo))
                .await
                .is_err(),
            "the request must be gone before transcription could finish"
        );

        // The task is detached, so poll for the row.
        let mut waited = Duration::ZERO;
        let step = Duration::from_millis(25);
        while list(&pool, Kind::Memo).await.unwrap().is_empty() && waited < Duration::from_secs(5) {
            tokio::time::sleep(step).await;
            waited += step;
        }
        let memos = list(&pool, Kind::Memo).await.unwrap();
        assert_eq!(
            memos.len(),
            1,
            "the memo must persist with nobody listening for the answer"
        );
        assert_eq!(memos[0].raw_text, "gravado em voz alta");

        let dictation = capture_and_record(
            pool.clone(),
            runtime(slow()),
            Kind::Dictation,
            Bytes::from_static(b"wav"),
            "wav",
            Duration::from_secs(3),
        );
        assert!(tokio::time::timeout(abandon, dictation).await.is_err());
        // Twice the transcriber's delay: long enough that a surviving task would have landed by now.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            list(&pool, Kind::Dictation).await.unwrap().is_empty(),
            "an abandoned dictation must leave nothing behind"
        );
    }

    /// The memos-only routes must not reach a dictation, even by its exact id.
    ///
    /// `voice_captures.id` is shared by both kinds, so an unscoped `WHERE id = ?` would let the memo
    /// routes serve and delete a dictation.
    #[tokio::test]
    async fn the_memo_routes_cannot_reach_a_dictation() {
        let pool = pool().await;
        let cleaned = Cleaned {
            text: "texto limpo".to_string(),
            state: CleanupState::Cleaned,
        };
        let id = record(
            &pool,
            Kind::Dictation,
            Duration::from_secs(2),
            "texto cru",
            &cleaned,
            None,
        )
        .await
        .unwrap();

        assert!(
            get(&pool, Kind::Memo, id).await.unwrap().is_none(),
            "a dictation must not be readable as a memo"
        );
        assert!(
            !delete(&pool, Kind::Memo, id).await.unwrap(),
            "the memo route must not delete a dictation"
        );
        assert!(
            get(&pool, Kind::Dictation, id).await.unwrap().is_some(),
            "and the dictation must still be there afterwards"
        );
    }

    /// Proves the whole pipeline against the REAL transcriber and the REAL cleanup model.
    ///
    /// `#[ignore]`: needs a CUDA whisper build, a running Ollama and a recording on disk. The other
    /// tests use a fake transcriber and cannot show that the configured command actually spawns.
    ///
    /// Run deliberately, from the repository root:
    ///   CARGO_TARGET_DIR=target/gate cargo test -p nucleos-core -- --ignored --nocapture real_pipeline
    ///
    /// Reads the same `~/.nucleos/voice.yaml` and `~/.nucleos/nucleos-models.yaml` as the daemon.
    #[tokio::test]
    #[ignore = "needs a CUDA whisper build, a running Ollama, and a probe recording"]
    async fn real_pipeline_transcribes_and_cleans_an_actual_recording() {
        let root = crate::machine_config::root().expect("this machine must have a home directory");
        let config =
            crate::config::load_voice_config(&root.join(crate::machine_config::VOICE_FILE));
        assert!(
            config.armed(),
            "`~/.nucleos/voice.yaml` must set enabled: true and a stt_command for this test to mean anything"
        );
        let models =
            crate::config::load_models_config(&root.join(crate::config::MODELS_CONFIG_FILE))
                .expect("the daemon's own models config must parse");
        let cleanup_model = models
            .voice_cleanup_model
            .clone()
            .expect("`voice_cleanup_model` must be set for this test to exercise cleanup");
        let voice = VoiceRuntime::from_config(&config, Some(cleanup_model));

        // 5.6s of TTS speech: valid for "does the command work", not for accuracy.
        let wav = std::fs::read("C:/Projects/whisper/probe_short.wav")
            .expect("the step-A probe recording must be on disk");

        let captured = capture(&voice, &wav, "wav", Duration::from_millis(5600))
            .await
            .expect("the configured transcriber must produce a transcript");

        println!("raw:     {:?}", captured.raw);
        println!("cleaned: {:?}", captured.cleaned.text);
        println!("state:   {:?}", captured.cleaned.state);

        assert!(
            !captured.raw.trim().is_empty(),
            "an empty transcript means the command ran and said nothing, which is a config failure"
        );
        // The probe says "prune dictations after 7 days"; its absence means the wrong file was read.
        assert!(
            captured.raw.to_lowercase().contains("dictation"),
            "the transcript does not match the probe recording: {:?}",
            captured.raw
        );
        // `Raw` would mean Ollama was unreachable, which makes the rest of this test vacuous.
        assert_ne!(
            captured.cleaned.state,
            CleanupState::Raw,
            "the cleanup model was not reached at all, so nothing here was exercised"
        );
        // The invariant, not the outcome: the numeral survives whether cleanup was accepted or refused.
        assert!(
            captured.cleaned.text.contains('7'),
            "the numeral did not survive cleanup: {:?}",
            captured.cleaned.text
        );
    }

    /// The guard the prompt could not enforce: a small model still spells "7" out, and a paraphrased
    /// number is worse than no cleanup.
    #[test]
    fn a_cleanup_that_spells_out_a_number_is_refused() {
        assert!(!accept_cleanup(
            "prune dictations after 7 days",
            "pruning dictations after seven days"
        ));
    }

    #[test]
    fn a_cleanup_that_keeps_the_digits_is_accepted() {
        // Only the numbers are protected; punctuation and filler removal are what cleanup is FOR.
        assert!(accept_cleanup(
            "um prune dictations after 7 days",
            "Prune dictations after 7 days."
        ));
    }

    #[test]
    fn a_cleanup_that_invents_a_number_is_refused() {
        // A year nobody said is added information; the ordered comparison sees the extra run.
        assert!(!accept_cleanup(
            "release version 1",
            "release version 1 of 2024"
        ));
    }

    #[test]
    fn a_cleanup_that_reorders_numbers_is_refused() {
        assert!(!accept_cleanup(
            "ports 8791 and 11434",
            "ports 11434 and 8791"
        ));
    }

    #[test]
    fn a_transcript_with_no_numbers_is_judged_on_length_alone() {
        assert!(accept_cleanup(
            "olá isto é uma frase",
            "Olá, isto é uma frase."
        ));
        assert!(!accept_cleanup(
            "uma frase inteira que foi dita em voz alta",
            "frase"
        ));
    }

    #[test]
    fn a_retracted_number_may_be_dropped_when_a_correction_marker_follows_it() {
        assert!(accept_cleanup(
            "ok so the meeting is at 9 am no wait 10 am on Monday",
            "OK, the meeting is at 10 am on Monday."
        ));
        assert!(accept_cleanup(
            "o código postal é 4700 digo 4710 de Braga",
            "O código postal é 4710 de Braga."
        ));
        assert!(accept_cleanup(
            "the deadline is March 5, I mean March 8 so we have time",
            "The deadline is March 8, so we have time."
        ));
        assert!(accept_cleanup(
            "marca a reunião às 14 não, espera, às 16 com a Inês",
            "Marca a reunião às 16 com a Inês."
        ));
    }

    #[test]
    fn a_dropped_number_without_a_marker_is_still_refused() {
        assert!(!accept_cleanup(
            "the meeting is at 9 am and then 10 am on Monday",
            "The meeting is at 10 am on Monday."
        ));
        // The marker has to sit right after the dropped run, not anywhere in the text.
        assert!(!accept_cleanup(
            "ports 8080 and 9090 for the api, no wait, for the web tier",
            "Ports 9090 for the API, for the web tier."
        ));
    }

    #[test]
    fn an_added_or_changed_number_is_refused_even_next_to_a_marker() {
        // Changed: the kept run is not one the speaker said.
        assert!(!accept_cleanup("at 9 am no wait 10 am", "At 11 am."));
        // Added: a digit run the raw text never had.
        assert!(!accept_cleanup(
            "at 9 am no wait 10 am",
            "At 10 am on 5 May."
        ));
        // Reordered.
        assert!(!accept_cleanup(
            "ports 8791 and 11434 I mean 9000",
            "Ports 9000 and 8791."
        ));
        // Spelling out the kept number is still a change.
        assert!(!accept_cleanup("at 9 am no wait 10 am", "At ten am."));
    }

    #[test]
    fn a_correction_marker_is_matched_as_whole_words() {
        assert!(self_correction_follows(" am, no wait 10 am"));
        assert!(self_correction_follows(", Aliás, o Carlos"));
        assert!(self_correction_follows(" quer dizer 12"));
        assert!(!self_correction_follows(" and then 10 am"));
        assert!(!self_correction_follows(" digossomething 10"));
        assert!(!self_correction_follows(""));
    }

    #[test]
    fn a_refused_chunk_falls_back_to_its_own_raw_text_and_keeps_the_others_cleaned() {
        let chunks = vec![
            "dia 23 de março às 15 horas ".to_string(),
            "tipo assim a equipa tem cinco pessoas".to_string(),
        ];
        let answers = vec![
            // Spelled the digits out: refused.
            "Dia vinte e três de março às quinze horas.".to_string(),
            " A equipa tem cinco pessoas. ".to_string(),
        ];

        let (merged, accepted) = merge_chunk_cleanups(&chunks, &answers);

        assert_eq!(accepted, 1);
        assert_eq!(
            merged.trim(),
            "dia 23 de março às 15 horas A equipa tem cinco pessoas."
        );
    }

    #[test]
    fn every_chunk_accepted_joins_trimmed_answers_with_one_space() {
        let chunks = vec![
            "um olá bom dia. ".to_string(),
            "um adeus a todos.".to_string(),
        ];
        let answers = vec!["Olá, bom dia.\n".to_string(), " Adeus a todos.".to_string()];

        let (merged, accepted) = merge_chunk_cleanups(&chunks, &answers);

        assert_eq!(accepted, 2);
        assert_eq!(merged, "Olá, bom dia. Adeus a todos. ");
    }

    #[test]
    fn no_chunk_accepted_reports_zero() {
        let chunks = vec!["marca para as 15 horas".to_string()];
        let answers = vec!["Marca para as 16 horas.".to_string()];

        let (_, accepted) = merge_chunk_cleanups(&chunks, &answers);

        assert_eq!(accepted, 0);
    }

    /// The hotkeys must survive the trip from the config file to the runtime; the núcleo never acts
    /// on them, so nothing else would notice them being dropped.
    #[test]
    fn the_hotkeys_reach_the_runtime_so_the_shell_can_obey_the_config() {
        let config = crate::config::VoiceConfig {
            enabled: true,
            stt_command: "whisper-cli -m model.bin".to_string(),
            hotkey: "Ctrl+Shift+D".to_string(),
            memo_hotkey: "Ctrl+Shift+M".to_string(),
            ..crate::config::VoiceConfig::default()
        };

        let runtime = VoiceRuntime::from_config(&config, None);

        assert_eq!(runtime.hotkey, "Ctrl+Shift+D");
        assert_eq!(runtime.memo_hotkey, "Ctrl+Shift+M");
    }

    /// A hint carrying a stray space from a hand-edited list must still match.
    #[test]
    fn a_hint_with_surrounding_whitespace_still_matches() {
        // Untrimmed, this folds to " nucleo ", which no single token can equal.
        let hints = vec!["  núcleo  ".to_string()];

        assert_eq!(apply_hints("o nucleo escreve", &hints), "o núcleo escreve");
    }

    #[test]
    fn blank_hints_are_dropped_rather_than_matching_everything() {
        let hints = vec!["   ".to_string(), String::new()];

        assert_eq!(apply_hints("texto intacto", &hints), "texto intacto");
    }

    // ---------------------------------------------------------------------------------------------
    // Conversation: the second consumer of this same pipeline.
    // ---------------------------------------------------------------------------------------------

    /// An `AppState` whose voice runtime is whatever the test needs and whose runner never runs.
    pub(crate) async fn conversing_state(voice: VoiceRuntime) -> AppState {
        AppState {
            startup_config: Default::default(),
            token: crate::auth::Token("t".into()),
            pool: pool().await,
            runner: Arc::new(crate::execution::runner::FakeCommandRunner::default()),
            triage_runner: None,
            local_triage_disabled: None,
            utility_model: None,
            assistants: std::sync::Arc::new(crate::assistants::NoAssistants),
            // A doctrine is a Telegram channel's standing instruction; a local conversation has none.
            channels: Default::default(),
            run_handles: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            run_messages: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            run_tails: Default::default(),
            fleet: Default::default(),
            turns: Default::default(),
            files_root: None,
            files_trash: None,
            email: Arc::new(crate::state::EmailRuntime::default()),
            voice: Arc::new(voice),
            browser: Arc::new(crate::browser::BrowserRuntime::disabled()),
            github: Arc::new(crate::integrations::github::GithubRuntime::default()),
            web: Arc::new(crate::integrations::web::WebRuntime::disabled()),
            quota: Arc::new(crate::quota::QuotaRuntime::disabled()),
            judge: Arc::new(crate::judge::JudgeRuntime::disabled()),
            calendar: Arc::new(crate::integrations::calendar::CalendarRuntime::default()),
            council: Arc::new(crate::council::CouncilRuntime::default()),
            workflow_library: None,
            machine_config_root: None,
            secrets: std::sync::Arc::new(crate::secrets::InMemorySecrets::default()),
            progress_timeout: crate::state::DEFAULT_PROGRESS_TIMEOUT,
            run_timeout: crate::state::DEFAULT_RUN_TIMEOUT,
        }
    }

    /// A voice runtime that hears `heard`, with hints armed. The cleanup model is named on purpose, so
    /// "cleanup was skipped" is assertable.
    fn hearing(heard: &str) -> VoiceRuntime {
        VoiceRuntime {
            armed: true,
            hints: hints(),
            cleanup_model: Some("qwen3.5:4b".to_string()),
            // Nothing listens here, so a cleanup that ran would fail visibly.
            ollama_base_url: "http://127.0.0.1:1".to_string(),
            transcriber: Some(Arc::new(crate::transcribe::FakeTranscriber::returning(
                heard,
            ))),
            ..VoiceRuntime::default()
        }
    }

    #[test]
    fn the_segment_kind_has_the_wire_spelling_the_shell_sends() {
        assert_eq!(Kind::Segment.as_str(), "segment");
        assert_eq!(
            serde_json::from_str::<Kind>("\"segment\"").unwrap(),
            Kind::Segment
        );
    }

    #[tokio::test]
    async fn a_segment_comes_back_stripped_and_nothing_is_recorded() {
        let state = conversing_state(hearing("muda o ficheiro câmbio")).await;
        let heard = segment(&state, b"fake wav", "wav", Duration::from_secs(3))
            .await
            .unwrap();

        assert_eq!(heard.text, "muda o ficheiro"); // the control word never reaches the caller
        assert_eq!(heard.verdict, Verdict::Closes);
        // Nothing was delivered and nothing was stored.
        assert!(list(&state.pool, Kind::Dictation).await.unwrap().is_empty());
        assert!(list(&state.pool, Kind::Memo).await.unwrap().is_empty());
    }

    #[test]
    fn the_draft_kind_has_the_wire_spelling_the_shell_sends() {
        assert_eq!(Kind::Draft.as_str(), "draft");
        assert_eq!(
            serde_json::from_str::<Kind>("\"draft\"").unwrap(),
            Kind::Draft
        );
    }

    /// A draft is returned WHOLE; `segment` would strip the closing word, silently eating a word said
    /// in a dictation. The same sentence goes to both paths.
    #[tokio::test]
    async fn a_draft_keeps_every_word_a_segment_would_strip() {
        let state = conversing_state(hearing("muda o ficheiro câmbio")).await;

        let drafted = draft(&state.voice, b"fake wav", "wav", Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(drafted.text, "muda o ficheiro câmbio");

        // The same audio through the other path loses the word.
        let segmented = segment(&state, b"fake wav", "wav", Duration::from_secs(3))
            .await
            .unwrap();
        assert_eq!(segmented.text, "muda o ficheiro");
    }

    /// Nothing is stored or cleaned up: a sentence in flight is re-transcribed several times a second,
    /// and a cleanup model invents words on a fragment.
    #[tokio::test]
    async fn a_draft_is_recorded_nowhere_and_cleaned_up_never() {
        let state = conversing_state(hearing("estou a meio de uma frase")).await;

        draft(&state.voice, b"fake wav", "wav", Duration::from_secs(2))
            .await
            .unwrap();

        assert!(list(&state.pool, Kind::Dictation).await.unwrap().is_empty());
        assert!(list(&state.pool, Kind::Memo).await.unwrap().is_empty());
    }

    /// `NothingHeard` becomes a 204 (as for `segment`), which the shell reads as "no words yet" and
    /// keeps the revision on screen.
    #[tokio::test]
    async fn a_draft_the_transcriber_heard_nothing_in_is_not_an_error() {
        let state = conversing_state(hearing("")).await;
        assert!(matches!(
            draft(&state.voice, b"fake wav", "wav", Duration::from_secs(1)).await,
            Err(CaptureError::NothingHeard)
        ));
    }

    #[tokio::test]
    async fn a_segment_the_transcriber_heard_nothing_in_is_not_an_error() {
        let state = conversing_state(hearing("")).await;
        // `capture_error` answers 204; the shell maps it to an empty `continues`, so a cough does not end a thought.
        assert!(matches!(
            segment(&state, b"fake wav", "wav", Duration::from_secs(1)).await,
            Err(CaptureError::NothingHeard)
        ));
    }

    /// The turn goes to the chat, and NOTHING is written to `voice_captures`.
    ///
    /// The absence is the assertion: the turn is already a chat message and a `runs` row. The turn
    /// goes through the installed `Turns`; what the assistant does with it is tested there.
    #[tokio::test]
    async fn a_conversation_is_sent_to_the_chat_and_recorded_nowhere_else() {
        let state = conversing_state(hearing("o que esta a correr?")).await;
        let turns = crate::assistant_types::RecordingTurns::install(&state);

        let conversed = converse(&state, "a-conversa", b"RIFF", "wav", Duration::from_secs(3))
            .await
            .expect("the turn was accepted");

        assert_eq!(conversed.text, "o que esta a correr?");
        assert!(conversed.turn_id.is_some());
        assert!(!conversed.queued);
        assert_eq!(
            turns.calls(),
            vec![(
                "a-conversa".to_owned(),
                "o que esta a correr?".to_owned(),
                crate::assistant_types::Origin::Voice
            )]
        );

        assert!(list(&state.pool, Kind::Dictation).await.unwrap().is_empty());
        assert!(list(&state.pool, Kind::Memo).await.unwrap().is_empty());
    }

    /// What the agent is asked is what was heard, with hints applied and nothing else done to it.
    ///
    /// Hints must run; cleanup must not (it would cost a round trip on the latency-bound path, and
    /// its failure falls back invisibly here).
    #[tokio::test]
    async fn the_agent_is_asked_exactly_what_was_heard() {
        let state = conversing_state(hearing("o nucleo esta a correr?")).await;
        let turns = crate::assistant_types::RecordingTurns::install(&state);

        let conversed = converse(&state, "hints", b"RIFF", "wav", Duration::from_secs(2))
            .await
            .unwrap();

        assert_eq!(conversed.text, "o núcleo esta a correr?");
        let asked: Vec<String> = turns.calls().into_iter().map(|(_, text, _)| text).collect();
        assert_eq!(asked, vec!["o núcleo esta a correr?".to_owned()]);
    }

    /// The turn is recorded as having arrived by voice, and survives the round trip.
    ///
    /// `Origin` is written to the row; a voice turn that came back as `shell` would answer in writing.
    #[test]
    fn a_spoken_turn_is_recorded_as_spoken() {
        assert_eq!(crate::assistant_types::Origin::Voice.as_wire(), "voice");
        assert_eq!(
            crate::assistant_types::Origin::from_wire(Some("voice")),
            crate::assistant_types::Origin::Voice
        );
    }

    /// There is no "current chat" in a daemon with no window, so a turn that names none is refused.
    #[tokio::test]
    async fn a_conversation_that_names_no_chat_is_refused_rather_than_guessed() {
        let state = conversing_state(hearing("olá")).await;

        assert_eq!(
            converse(&state, "   ", b"RIFF", "wav", Duration::from_secs(1)).await,
            Err(CaptureError::NoChat)
        );
        // Refused before the transcriber ran: there was nowhere to send the answer.
        let runs: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM runs")
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(runs, 0);
    }

    /// A machine with an STT engine and no TTS one still converses — it just answers in writing.
    ///
    /// Guards against collapsing `speaks` into `armed`.
    #[test]
    fn hearing_without_speaking_is_a_working_pillar() {
        let config = crate::config::VoiceConfig {
            enabled: true,
            stt_command: "whisper-cli -m model.bin".to_string(),
            tts_command: String::new(),
            ..Default::default()
        };

        assert!(config.armed());
        assert!(!config.speaks());
        assert!(transcriber_for(&config).is_some());
        assert!(speaker_for(&config).is_none());
    }

    /// A resident engine is a voice too — `speaks()` may not be a synonym for `tts_command`.
    ///
    /// Guards against a capability check that names only `tts_command`.
    #[test]
    fn a_resident_engine_is_a_voice_even_with_no_command() {
        let config = crate::config::VoiceConfig {
            enabled: true,
            stt_command: "whisper-cli".to_string(),
            tts_url: "http://127.0.0.1:5017".to_string(),
            ..Default::default()
        };

        assert!(config.speaks());
        assert!(speaker_for(&config).is_some());
    }

    /// Both set is not an error, and the URL wins: the command is never consulted.
    #[tokio::test]
    async fn a_resident_engine_wins_over_a_spawning_one() {
        let config = crate::config::VoiceConfig {
            enabled: true,
            stt_command: "whisper-cli".to_string(),
            tts_command: "no-such-program-anywhere".to_string(),
            // Nothing listens here: the failure must be a refused connection, not a missing program.
            tts_url: "http://127.0.0.1:1".to_string(),
            ..Default::default()
        };

        let speaker = speaker_for(&config).expect("both configured means a speaker exists");
        let error = speaker.speak("olá").await.unwrap_err();
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused,
            "the spawning speaker was built instead of the resident one: {error}"
        );
    }

    /// A resident transcriber is built when `stt_url` is set, and it wins over a command; the two
    /// implementations are told apart by failure signature (refused connection vs missing program).
    #[tokio::test]
    async fn a_resident_transcriber_wins_over_a_spawning_one() {
        let config = crate::config::VoiceConfig {
            enabled: true,
            stt_command: "no-such-program-anywhere".to_string(),
            // Nothing listens here, which is the point.
            stt_url: "http://127.0.0.1:1".to_string(),
            ..Default::default()
        };

        let transcriber = transcriber_for(&config).expect("either key means a transcriber exists");
        let error = transcriber
            .transcribe(b"RIFF", "wav", std::time::Duration::from_secs(1))
            .await
            .unwrap_err();
        assert_eq!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused,
            "the spawning transcriber was built instead of the resident one: {error}"
        );
    }

    /// And `stt_url` alone is enough: the pillar must not need a command it will never run.
    #[test]
    fn a_resident_transcriber_needs_no_command_beside_it() {
        let config = crate::config::VoiceConfig {
            enabled: true,
            stt_url: "http://127.0.0.1:5018".to_string(),
            ..Default::default()
        };

        assert!(config.armed());
        assert!(transcriber_for(&config).is_some());
    }

    /// And a voice configured on a pillar that is off is not a capability either.
    #[test]
    fn a_speaker_without_a_transcriber_is_not_a_capability() {
        let config = crate::config::VoiceConfig {
            enabled: true,
            stt_command: String::new(),
            tts_command: "piper -m voz.onnx -f -".to_string(),
            ..Default::default()
        };

        assert!(!config.armed());
        assert!(!config.speaks());
        assert!(speaker_for(&config).is_none());
    }

    // ---------------------------------------------------------------------------------------------
    // Speech: one unit of an answer at a time.
    // ---------------------------------------------------------------------------------------------

    /// A finished local turn whose answer is `answer`, as `spawn_local_turn` would have left it.
    async fn finished_local_turn(pool: &sqlx::SqlitePool, answer: &str) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, session_id, chat_id, answered_by, stdout, created_at) \
             VALUES ('perguntei', 'completed', 'assistant', 's', 'c', 'local', ?, ?)",
        )
        .bind(answer)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    /// A finished HOSTED turn (OpenRouter): same plain `stdout` as `finished_local_turn`, different `answered_by`.
    async fn finished_hosted_turn(pool: &sqlx::SqlitePool, answer: &str) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, session_id, chat_id, answered_by, stdout, created_at) \
             VALUES ('perguntei', 'completed', 'assistant', 's', 'c', 'openrouter', ?, ?)",
        )
        .bind(answer)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    /// A running turn, as it looks for every poll before the answer exists.
    async fn running_turn(pool: &sqlx::SqlitePool, status: &str) -> i64 {
        sqlx::query(
            "INSERT INTO runs (prompt, status, mode, session_id, chat_id, answered_by, created_at) \
             VALUES ('perguntei', ?, 'assistant', 's', 'c', 'local', ?)",
        )
        .bind(status)
        .bind(chrono::Utc::now().to_rfc3339())
        .execute(pool)
        .await
        .unwrap()
        .last_insert_rowid()
    }

    fn speaking(audio: &[u8]) -> VoiceRuntime {
        VoiceRuntime {
            armed: true,
            speaker: Some(Arc::new(
                crate::integrations::speak::FakeSpeaker::returning(audio),
            )),
            ..VoiceRuntime::default()
        }
    }

    async fn body_of(response: axum::response::Response) -> Vec<u8> {
        axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap()
            .to_vec()
    }

    /// Sentence by sentence, then `404` to stop a hands-free client; a `204` there would poll forever.
    #[tokio::test]
    async fn a_finished_answer_is_spoken_one_sentence_at_a_time_and_then_ends() {
        let state = conversing_state(speaking(b"RIFFfake")).await;
        let turn = finished_local_turn(&state.pool, "Esta a correr. Acabou agora.").await;

        let first = get_turn_speech(State(state.clone()), Path((turn, 0)))
            .await
            .into_response();
        assert_eq!(first.status(), StatusCode::OK);
        assert_eq!(
            first
                .headers()
                .get(axum::http::header::CONTENT_TYPE)
                .unwrap(),
            "audio/wav"
        );
        assert_eq!(body_of(first).await, b"RIFFfake");

        let second = get_turn_speech(State(state.clone()), Path((turn, 1)))
            .await
            .into_response();
        assert_eq!(second.status(), StatusCode::OK);

        let past_the_end = get_turn_speech(State(state.clone()), Path((turn, 2)))
            .await
            .into_response();
        assert_eq!(past_the_end.status(), StatusCode::NOT_FOUND);
    }

    /// Catches an off-by-one that synthesises unit 0 for every index.
    #[tokio::test]
    async fn each_index_speaks_its_own_sentence() {
        let fake = Arc::new(crate::integrations::speak::FakeSpeaker::returning(b"RIFF"));
        let state = conversing_state(VoiceRuntime {
            armed: true,
            speaker: Some(fake.clone()),
            ..VoiceRuntime::default()
        })
        .await;
        let turn = finished_local_turn(&state.pool, "Primeira. Segunda.").await;

        for index in 0..2 {
            let _ = get_turn_speech(State(state.clone()), Path((turn, index)))
                .await
                .into_response();
        }
        assert_eq!(fake.said(), vec!["Primeira.", "Segunda."]);
    }

    /// A hosted turn's answer is spoken, not swallowed as unparsed JSONL.
    ///
    /// `answer_so_far` must recognise hosted turns via `answered_by_a_local_agent_loop`; otherwise the
    /// plain answer falls to the JSONL branch, `extract_reply` finds no `result` event, and nothing is spoken.
    #[tokio::test]
    async fn a_hosted_turns_answer_is_spoken_not_swallowed_as_unparsed_jsonl() {
        let fake = Arc::new(crate::integrations::speak::FakeSpeaker::returning(b"RIFF"));
        let state = conversing_state(VoiceRuntime {
            armed: true,
            speaker: Some(fake.clone()),
            ..VoiceRuntime::default()
        })
        .await;
        let turn = finished_hosted_turn(&state.pool, "A resposta veio do modelo alojado.").await;

        let _ = get_turn_speech(State(state), Path((turn, 0)))
            .await
            .into_response();

        assert_eq!(fake.said(), vec!["A resposta veio do modelo alojado."]);
    }

    /// A turn still thinking answers `204`, which means "ask again" and not "there is nothing".
    ///
    /// A local turn streams nothing, so every poll before the end looks like this one.
    #[tokio::test]
    async fn a_turn_that_is_still_thinking_says_ask_again() {
        let state = conversing_state(speaking(b"RIFF")).await;
        let turn = running_turn(&state.pool, "running").await;

        let response = get_turn_speech(State(state), Path((turn, 0)))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
    }

    /// A turn that failed has no more text coming, so it ends rather than being polled forever.
    #[tokio::test]
    async fn a_turn_that_failed_ends_instead_of_waiting() {
        let state = conversing_state(speaking(b"RIFF")).await;
        let turn = running_turn(&state.pool, "failed").await;

        let response = get_turn_speech(State(state), Path((turn, 0)))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// No speaker is a `503`: the capability is absent, so the window reads the answer instead.
    #[tokio::test]
    async fn a_machine_with_no_voice_says_so() {
        let state = conversing_state(VoiceRuntime {
            armed: true,
            ..VoiceRuntime::default()
        })
        .await;
        let turn = finished_local_turn(&state.pool, "Qualquer coisa.").await;

        let response = get_turn_speech(State(state), Path((turn, 0)))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// A turn nobody ever created is a 404 and not a silence.
    #[tokio::test]
    async fn speech_for_a_turn_that_does_not_exist_is_not_found() {
        let state = conversing_state(speaking(b"RIFF")).await;

        let response = get_turn_speech(State(state), Path((4321, 0)))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }

    /// An engine that breaks is reported as a gateway failure, not as an empty answer.
    #[tokio::test]
    async fn a_broken_speaker_is_reported_rather_than_silent() {
        let state = conversing_state(VoiceRuntime {
            armed: true,
            speaker: Some(Arc::new(crate::integrations::speak::FakeSpeaker::failing(
                std::io::ErrorKind::NotFound,
                "piper is not installed",
            ))),
            ..VoiceRuntime::default()
        })
        .await;
        let turn = finished_local_turn(&state.pool, "Isto devia soar.").await;

        let response = get_turn_speech(State(state), Path((turn, 0)))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    }

    /// The window is told the conversation chord and whether anything can speak.
    #[test]
    fn the_runtime_carries_the_third_chord_and_whether_there_is_a_voice() {
        let config = crate::config::VoiceConfig {
            enabled: true,
            stt_command: "whisper-cli".to_string(),
            tts_command: "piper -m voz.onnx -f -".to_string(),
            conversation_hotkey: "Ctrl+Alt+C".to_string(),
            ..Default::default()
        };
        let runtime = VoiceRuntime::from_config(&config, None);

        assert_eq!(runtime.conversation_hotkey, "Ctrl+Alt+C");
        assert_eq!(runtime.tts_command, "piper -m voz.onnx -f -");
        assert!(runtime.speaker.is_some());
    }

    /// The capture chord reaches the shell through `/voice/config` like the others.
    #[tokio::test]
    async fn the_voice_config_readout_carries_the_capture_chord() {
        let config = crate::config::VoiceConfig {
            capture_hotkey: "Ctrl+Alt+N".to_string(),
            ..Default::default()
        };
        let state = conversing_state(VoiceRuntime::from_config(&config, None)).await;

        let response = get_config(State(state)).await.into_response();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();

        assert_eq!(body["capture_hotkey"], "Ctrl+Alt+N");
    }

    /// Nothing is synthesised until asked for, which makes barge-in free.
    #[tokio::test]
    async fn a_unit_nobody_asks_for_is_never_synthesised() {
        let fake = Arc::new(crate::integrations::speak::FakeSpeaker::returning(b"RIFF"));
        let state = conversing_state(VoiceRuntime {
            armed: true,
            speaker: Some(fake.clone()),
            ..VoiceRuntime::default()
        })
        .await;
        let turn = finished_local_turn(&state.pool, "Uma. Duas. Tres. Quatro.").await;

        // One sentence asked for, as a client interrupted after the first would have done.
        let _ = get_turn_speech(State(state), Path((turn, 0)))
            .await
            .into_response();

        assert_eq!(
            fake.calls(),
            1,
            "three unheard sentences were synthesised anyway"
        );
    }
}
