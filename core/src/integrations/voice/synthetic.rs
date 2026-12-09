//! The voice turn's two-field answer and the synthetic turn (voice-supervisor phase 2, spec §7).
//!
//! A voice turn is a `runs` row. Two things live here because `voice.rs` is a size-capped file:
//!
//! - **Two fields.** `voice_speech` is what is said; `voice_detail` is what is shown. The speech
//!   route reads `voice_speech` only (`stored_speech`), and the one route that reads `voice_detail`
//!   (`get_turn_detail_speech`) is called only on an explicit request. Nothing else synthesizes it.
//! - **The synthetic turn.** Text the core wrote itself has no owner question, so it gets a row of
//!   its own with `voice_speech` set, and is then spoken through the EXISTING
//!   `GET /voice/turns/{turn_id}/speech/{index}`. There is deliberately no `POST /voice/speak`: a
//!   route that synthesizes arbitrary text would be a new capability in the core.
//!
//! The supervisor (an HTTP client of the daemon over loopback) reaches this through
//! `POST /voice/turns/synthetic` (`post_synthetic_turn`), which only STORES text and answers a
//! `turn_id`; audio still comes from the speech route.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::IntoResponse;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

use crate::state::AppState;

/// `runs.mode` of a synthetic turn. Not an assistant turn: it has no chat and no agent behind it.
pub const SYNTHETIC_MODE: &str = "voice_synthetic";

/// Longest synthetic text accepted. A synthetic turn is a sentence or two, not a document.
pub const MAX_SYNTHETIC_CHARS: usize = 2_000;

/// A supervisor answer: what is said and what is shown.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
pub struct TwoFieldAnswer {
    pub speech: String,
    #[serde(default)]
    pub detail: String,
}

/// Creates a turn for text the core generated locally and returns its id.
///
/// Born `completed`, so the speech route treats the text as final and ends with 404 after the last
/// unit. `stdout` is left empty on purpose: the only copy that can be spoken is `voice_speech`.
pub async fn create_synthetic_turn(pool: &SqlitePool, text: &str) -> Result<i64, sqlx::Error> {
    let now = chrono::Utc::now().to_rfc3339();
    sqlx::query_scalar(
        "INSERT INTO runs (prompt, status, mode, origin, voice_speech, created_at, completed_at) \
         VALUES ('', 'completed', ?, 'voice', ?, ?, ?) RETURNING id",
    )
    .bind(SYNTHETIC_MODE)
    .bind(text)
    .bind(&now)
    .bind(&now)
    .fetch_one(pool)
    .await
}

/// Stores the supervisor's answer on its turn as two separate fields.
pub async fn store_two_field_answer(
    pool: &SqlitePool,
    turn_id: i64,
    answer: &TwoFieldAnswer,
) -> Result<bool, sqlx::Error> {
    let done = sqlx::query("UPDATE runs SET voice_speech = ?, voice_detail = ? WHERE id = ?")
        .bind(&answer.speech)
        .bind(&answer.detail)
        .bind(turn_id)
        .execute(pool)
        .await?;
    Ok(done.rows_affected() > 0)
}

/// The text a turn says aloud and whether it is final, when the turn stores a `voice_speech`.
/// `None` means "not a two-field turn": the caller falls back to the run's own answer. Reads
/// `voice_speech` and never `voice_detail`.
pub async fn stored_speech(pool: &SqlitePool, turn_id: i64) -> Option<(String, bool)> {
    let row: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT status, voice_speech FROM runs WHERE id = ?")
            .bind(turn_id)
            .fetch_optional(pool)
            .await
            .ok()?;
    let (status, speech) = row?;
    Some((speech?, status != "running"))
}

/// The long form, for the screen and for an explicit "read me that" — nothing else calls this.
pub async fn stored_detail(pool: &SqlitePool, turn_id: i64) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>("SELECT voice_detail FROM runs WHERE id = ?")
        .bind(turn_id)
        .fetch_optional(pool)
        .await
        .ok()?
        .flatten()
        .filter(|detail| !detail.trim().is_empty())
}

#[derive(Debug, Deserialize)]
pub struct SyntheticTurnRequest {
    pub text: String,
}

#[derive(Debug, Serialize)]
pub struct SyntheticTurnCreated {
    pub turn_id: i64,
}

/// `POST /voice/turns/synthetic` — stores text the caller wants said and answers the turn's id.
///
/// Synthesizes nothing and returns no audio: the caller fetches
/// `GET /voice/turns/{turn_id}/speech/0..` like it does for any answer.
pub async fn post_synthetic_turn(
    State(state): State<AppState>,
    axum::Json(request): axum::Json<SyntheticTurnRequest>,
) -> impl IntoResponse {
    let text = request.text.trim();
    if text.is_empty() || text.chars().count() > MAX_SYNTHETIC_CHARS {
        return (StatusCode::BAD_REQUEST, "text must be 1..=2000 characters").into_response();
    }
    match create_synthetic_turn(&state.pool, text).await {
        Ok(turn_id) => (
            StatusCode::CREATED,
            axum::Json(SyntheticTurnCreated { turn_id }),
        )
            .into_response(),
        Err(error) => {
            tracing::warn!(%error, "voice: synthetic turn not stored");
            (StatusCode::INTERNAL_SERVER_ERROR, "database error").into_response()
        }
    }
}

/// `GET /voice/turns/{turn_id}/detail/{index}` — one unit of the turn's `detail`, as WAV.
///
/// The only path that synthesizes `detail`, and it exists to answer an explicit "read me that".
/// Same answers as the speech route: 200 audio, 404 no such detail or no further unit, 503 no
/// speaker.
pub async fn get_turn_detail_speech(
    State(state): State<AppState>,
    Path((turn_id, index)): Path<(i64, usize)>,
) -> impl IntoResponse {
    let Some(speaker) = state.voice.speaker.clone() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "no speaker is configured; the detail will have to be read",
        )
            .into_response();
    };
    let Some(detail) = stored_detail(&state.pool, turn_id).await else {
        return (StatusCode::NOT_FOUND, "no detail for this turn").into_response();
    };
    let units = crate::integrations::speak::speakable(&detail, true);
    let Some(unit) = units.get(index) else {
        return (StatusCode::NOT_FOUND, "no further speech").into_response();
    };
    match speaker.speak(unit).await {
        Ok(audio) => (
            StatusCode::OK,
            [(axum::http::header::CONTENT_TYPE, "audio/wav")],
            audio,
        )
            .into_response(),
        Err(error) => {
            tracing::warn!(%error, turn_id, index, "voice: detail synthesis failed");
            (StatusCode::BAD_GATEWAY, "the speaker failed").into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::voice::tests::conversing_state;
    use crate::integrations::voice::{VoiceRuntime, get_turn_speech};
    use std::sync::Arc;

    async fn state_with(fake: Arc<crate::integrations::speak::FakeSpeaker>) -> AppState {
        conversing_state(VoiceRuntime {
            armed: true,
            speaker: Some(fake),
            ..VoiceRuntime::default()
        })
        .await
    }

    /// FORM test: the speech route reads `voice_speech` only. A very long `detail` stored on the
    /// turn is never handed to the synthesizer unless the detail route is called.
    #[tokio::test]
    async fn a_long_detail_is_never_synthesized_unasked() {
        let fake = Arc::new(crate::integrations::speak::FakeSpeaker::returning(b"RIFF"));
        let state = state_with(fake.clone()).await;
        let turn = create_synthetic_turn(&state.pool, "Placeholder.")
            .await
            .unwrap();
        let long = "Linha de detalhe muito comprida. ".repeat(40);
        store_two_field_answer(
            &state.pool,
            turn,
            &TwoFieldAnswer {
                speech: "Duas frases. Chega.".into(),
                detail: long,
            },
        )
        .await
        .unwrap();

        // Drain the speech route until it ends.
        for index in 0..10 {
            let response = get_turn_speech(State(state.clone()), Path((turn, index)))
                .await
                .into_response();
            if response.status() != StatusCode::OK {
                assert_eq!(response.status(), StatusCode::NOT_FOUND);
                break;
            }
        }
        assert_eq!(fake.said(), vec!["Duas frases.", "Chega."]);

        // Only the explicit route reaches detail.
        let asked = get_turn_detail_speech(State(state.clone()), Path((turn, 0)))
            .await
            .into_response();
        assert_eq!(asked.status(), StatusCode::OK);
        assert!(fake.said().last().unwrap().contains("detalhe"));
    }

    /// A synthetic turn is spoken through the existing speech route, with no owner question.
    #[tokio::test]
    async fn a_synthetic_turn_speaks_via_the_existing_route() {
        let fake = Arc::new(crate::integrations::speak::FakeSpeaker::returning(b"RIFF"));
        let state = state_with(fake.clone()).await;
        let turn = create_synthetic_turn(&state.pool, "Queres mesmo descartar?")
            .await
            .unwrap();

        let prompt: String = sqlx::query_scalar("SELECT prompt FROM runs WHERE id = ?")
            .bind(turn)
            .fetch_one(&state.pool)
            .await
            .unwrap();
        assert_eq!(prompt, "");

        let first = get_turn_speech(State(state.clone()), Path((turn, 0)))
            .await
            .into_response();
        assert_eq!(first.status(), StatusCode::OK);
        let past = get_turn_speech(State(state.clone()), Path((turn, 1)))
            .await
            .into_response();
        assert_eq!(past.status(), StatusCode::NOT_FOUND);
        assert_eq!(fake.said(), vec!["Queres mesmo descartar?"]);
    }

    #[tokio::test]
    async fn a_turn_without_detail_has_none_to_read() {
        let fake = Arc::new(crate::integrations::speak::FakeSpeaker::returning(b"RIFF"));
        let state = state_with(fake.clone()).await;
        let turn = create_synthetic_turn(&state.pool, "Ok.").await.unwrap();
        let response = get_turn_detail_speech(State(state), Path((turn, 0)))
            .await
            .into_response();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert_eq!(fake.calls(), 0);
    }
}
