//! The voice pillar's wire side in the shell: frame the audio, ask the núcleo, report what happened.
//!
//! `voice.rs` decides, `dictation.rs` touches the desktop, and this module is the part in between that
//! talks to the loopback daemon. It is split the same way they are: every rule is a pure function with
//! a test, and the two commands at the bottom only string them together.
//!
//! The microphone stays in the webview (`dictation.rs` says why `cpal` cannot be linked here). What
//! changed is what crosses the boundary: the webview hands over the raw 16 kHz mono 16-bit PCM it
//! captured as the BODY of an IPC call (`voice_submit`), which Tauri carries as bytes rather than as a
//! JSON array, and this process frames it as WAV, posts it, and delivers the answer. The limits come
//! from the daemon (`GET /voice/config`), never from a constant here, so the two sides cannot drift.

use std::sync::Mutex;

use serde::Serialize;
use serde_json::Value;
use tauri::image::Image;
use tauri::ipc::{InvokeBody, Request};
use tauri::{AppHandle, Emitter, Manager};

use crate::dictation::{self, Delivery, Dictation, Kind};
use crate::voice::Phase;

const DAEMON_URL: &str = "http://127.0.0.1:8791";
const TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// What the capture is sampled at, and so what the daemon's transcriber is promised.
pub const SAMPLE_RATE: u32 = 16_000;
const CHANNELS: u16 = 1;
const BITS: u16 = 16;
const BYTES_PER_MS: u64 = (SAMPLE_RATE as u64) * (CHANNELS as u64) * (BITS as u64 / 8) / 1000;

/// Emitted when one or more configured chords could not be registered. Payload: `[HotkeyFailure]`.
pub const HOTKEYS_FAILED_EVENT: &str = "voice://hotkeys-failed";

/// The tray icon's id, so the phase can find it again after `setup` built it.
pub const TRAY_ID: &str = "nucleos-tray";

// -------------------------------------------------------------------------------------------------
// Limits, from the daemon
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    pub max_seconds: u64,
    pub max_body_bytes: u64,
}

/// Reads the two limits out of the `GET /voice/config` body.
///
/// Both are required. A missing one is an error rather than a default, because a default would be a
/// shell constant by another name and the daemon would be refusing recordings the shell had allowed.
pub fn parse_limits(config: &Value) -> Result<Limits, String> {
    let number = |key: &str| {
        config
            .get(key)
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .ok_or_else(|| format!("the voice config has no usable `{key}`"))
    };
    Ok(Limits {
        max_seconds: number("max_capture_seconds")?,
        max_body_bytes: number("max_body_bytes")?,
    })
}

/// How long a PCM buffer plays for, in milliseconds.
pub fn duration_ms(pcm_len: usize) -> u64 {
    pcm_len as u64 / BYTES_PER_MS
}

/// Whether this recording may be sent at all.
///
/// Refused here so the person gets the sentence at once instead of after a few megabytes crossed the
/// loopback only to be turned away.
pub fn check_fits(pcm_len: usize, limits: Limits) -> Result<(), String> {
    if pcm_len == 0 {
        return Err("nothing was recorded".to_string());
    }
    if !pcm_len.is_multiple_of(2) {
        return Err("the recording is not 16-bit audio".to_string());
    }
    let seconds = duration_ms(pcm_len) / 1000;
    if seconds > limits.max_seconds {
        return Err(format!(
            "the recording is {seconds}s, over the {}s limit",
            limits.max_seconds
        ));
    }
    if (pcm_len as u64 + WAV_HEADER as u64) > limits.max_body_bytes {
        return Err("the recording is larger than the núcleo accepts".to_string());
    }
    Ok(())
}

// -------------------------------------------------------------------------------------------------
// WAV framing
// -------------------------------------------------------------------------------------------------

const WAV_HEADER: usize = 44;

/// Wraps little-endian 16-bit mono PCM at 16 kHz in a canonical 44-byte WAV header, in memory.
pub fn wav_frame(pcm: &[u8]) -> Vec<u8> {
    let data_len = pcm.len() as u32;
    let block_align = CHANNELS * BITS / 8;
    let mut wav = Vec::with_capacity(WAV_HEADER + pcm.len());
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_len).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&CHANNELS.to_le_bytes());
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * block_align as u32).to_le_bytes());
    wav.extend_from_slice(&block_align.to_le_bytes());
    wav.extend_from_slice(&BITS.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_len.to_le_bytes());
    wav.extend_from_slice(pcm);
    wav
}

// -------------------------------------------------------------------------------------------------
// The request and its answer
// -------------------------------------------------------------------------------------------------

pub fn capture_url(kind: Kind, duration_ms: u64) -> String {
    let kind = match kind {
        Kind::Dictation => "dictation",
        Kind::Memo => "memo",
    };
    format!("{DAEMON_URL}/voice/capture?kind={kind}&duration_ms={duration_ms}&format=wav")
}

#[derive(Debug, Clone, PartialEq)]
pub enum Heard {
    /// A 204: the audio held no speech.
    Nothing,
    Text {
        id: Value,
        text: String,
        /// True when the text is the transcript as heard, not the cleaned one: the cleanup pass was
        /// skipped or its output was discarded as too short. One boolean, so the tab has one thing to
        /// show instead of two states to reconcile.
        raw: bool,
    },
}

/// Turns the daemon's answer into one of the shapes the shell acts on.
pub fn parse_capture(status: u16, body: &str) -> Result<Heard, String> {
    if status == 204 {
        return Ok(Heard::Nothing);
    }
    if !(200..300).contains(&status) {
        return Err(format!("the núcleo refused the recording ({status})"));
    }
    let value: Value =
        serde_json::from_str(body).map_err(|_| "the núcleo's answer was not JSON".to_string())?;
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .ok_or_else(|| "the núcleo's answer carried no text".to_string())?
        .to_string();
    let raw = value.get("state").and_then(Value::as_str) != Some("cleaned");
    Ok(Heard::Text {
        id: value.get("id").cloned().unwrap_or(Value::Null),
        text,
        raw,
    })
}

/// What `voice_submit` hands back to the webview.
#[derive(Debug, Clone, Serialize)]
pub struct Submitted {
    pub kind: Kind,
    /// False when the audio held no speech; everything below is then empty.
    pub heard: bool,
    pub id: Value,
    pub text: String,
    pub raw: bool,
    /// `None` for a memo, which is filed and never typed anywhere.
    pub delivery: Option<Delivery>,
}

// -------------------------------------------------------------------------------------------------
// The tray follows the phase
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayView {
    pub recording: bool,
    pub tooltip: &'static str,
}

pub fn tray_view(phase: Phase) -> TrayView {
    match phase {
        Phase::Idle => TrayView {
            recording: false,
            tooltip: "NucleOS",
        },
        Phase::Recording => TrayView {
            recording: true,
            tooltip: "NucleOS - recording",
        },
        Phase::Transcribing => TrayView {
            recording: false,
            tooltip: "NucleOS - transcribing",
        },
    }
}

/// A red disc on a transparent square: what the tray shows while the microphone is open.
pub fn recording_rgba(size: u32) -> Vec<u8> {
    let mut rgba = Vec::with_capacity((size * size * 4) as usize);
    let centre = (size as f32 - 1.0) / 2.0;
    let radius = size as f32 / 2.0 - 1.0;
    for y in 0..size {
        for x in 0..size {
            let (dx, dy) = (x as f32 - centre, y as f32 - centre);
            if dx * dx + dy * dy <= radius * radius {
                rgba.extend_from_slice(&[0xE5, 0x1C, 0x23, 0xFF]);
            } else {
                rgba.extend_from_slice(&[0, 0, 0, 0]);
            }
        }
    }
    rgba
}

/// Points the tray at the phase. A tray that is missing (Linux without one) is not an error.
pub fn sync_tray(app: &AppHandle, phase: Phase) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    let view = tray_view(phase);
    let icon = if view.recording {
        Some(Image::new_owned(recording_rgba(32), 32, 32))
    } else {
        app.default_window_icon().cloned()
    };
    if let Some(icon) = icon {
        let _ = tray.set_icon(Some(icon));
    }
    let _ = tray.set_tooltip(Some(view.tooltip));
}

// -------------------------------------------------------------------------------------------------
// Chords that did not register
// -------------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct HotkeyFailure {
    /// `dictation`, `memo`, `conversation` or `capture`.
    pub role: &'static str,
    pub chord: String,
    pub reason: String,
}

/// The failures of the last registration, kept so a tab that mounts after it can still ask.
#[derive(Default)]
pub struct HotkeyReport {
    failures: Mutex<Vec<HotkeyFailure>>,
}

impl HotkeyReport {
    pub fn replace(&self, failures: Vec<HotkeyFailure>) {
        if let Ok(mut held) = self.failures.lock() {
            *held = failures;
        }
    }

    pub fn current(&self) -> Vec<HotkeyFailure> {
        self.failures.lock().map(|f| f.clone()).unwrap_or_default()
    }
}

/// Records a registration's failures and tells the webview. Always emits, an empty list included, so
/// a banner from an earlier failed attempt clears when the chords are fixed.
pub fn report_failures(app: &AppHandle, failures: Vec<HotkeyFailure>) {
    app.state::<HotkeyReport>().replace(failures.clone());
    let _ = app.emit(HOTKEYS_FAILED_EVENT, failures);
}

/// Which combinations could not be registered, with the role each was meant for.
#[tauri::command]
pub fn voice_hotkey_failures(report: tauri::State<'_, HotkeyReport>) -> Vec<HotkeyFailure> {
    report.current()
}

// -------------------------------------------------------------------------------------------------
// The command
// -------------------------------------------------------------------------------------------------

fn client() -> Result<reqwest::Client, String> {
    // reqwest is built with `rustls-no-provider`; `ring` is already in the build for the updater.
    let _ = rustls::crypto::ring::default_provider().install_default();
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(TIMEOUT)
        .build()
        .map_err(|e| format!("daemon_client: {e}"))
}

async fn fetch_limits(client: &reqwest::Client, token: &str) -> Result<Limits, String> {
    let response = client
        .get(format!("{DAEMON_URL}/voice/config"))
        .bearer_auth(token)
        .send()
        .await
        .map_err(|e| format!("daemon_unreachable: {e}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "the núcleo refused the voice config ({})",
            response.status().as_u16()
        ));
    }
    let config: Value = response
        .json()
        .await
        .map_err(|_| "the voice config was not JSON".to_string())?;
    parse_limits(&config)
}

async fn transcribe(pcm: &[u8], kind: Kind) -> Result<Heard, String> {
    let token = crate::get_daemon_token()?;
    let client = client()?;
    let limits = fetch_limits(&client, &token).await?;
    check_fits(pcm.len(), limits)?;
    let response = client
        .post(capture_url(kind, duration_ms(pcm.len())))
        .bearer_auth(&token)
        .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
        .body(wav_frame(pcm))
        .send()
        .await
        .map_err(|e| format!("daemon_unreachable: {e}"))?;
    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    parse_capture(status, &body)
}

/// Takes the recording the webview captured, has the núcleo transcribe it, and delivers the text.
///
/// The body is the raw PCM (16 kHz, mono, signed 16-bit little-endian), sent with `invoke(cmd, bytes)`.
/// Whatever happens the shell ends `Idle`, so a failed capture never leaves the hotkey absorbed.
#[tauri::command]
pub async fn voice_submit(app: AppHandle, request: Request<'_>) -> Result<Submitted, String> {
    let InvokeBody::Raw(pcm) = request.body() else {
        return Err("voice_submit takes the raw audio bytes as its body".to_string());
    };
    let pcm = pcm.clone();
    let result = run_submit(&app, pcm).await;
    if result.is_err() {
        dictation::abandon_now(&app.state::<Dictation>());
    }
    sync_tray(&app, Phase::Idle);
    result
}

async fn run_submit(app: &AppHandle, pcm: Vec<u8>) -> Result<Submitted, String> {
    let kind = dictation::begin_submit(&app.state::<Dictation>())?;
    let heard = transcribe(&pcm, kind).await?;
    let Heard::Text { id, text, raw } = heard else {
        dictation::abandon_now(&app.state::<Dictation>());
        return Ok(Submitted {
            kind,
            heard: false,
            id: Value::Null,
            text: String::new(),
            raw: false,
            delivery: None,
        });
    };
    let delivery = if kind == Kind::Dictation {
        let typed = text.clone();
        let handle = app.clone();
        // Waiting for the chord and the clipboard sleeps; keep that off the async workers.
        let delivered = tauri::async_runtime::spawn_blocking(move || {
            dictation::finish_paste(&handle.state::<Dictation>(), &typed)
        })
        .await
        .map_err(|e| e.to_string())??;
        Some(delivered)
    } else {
        dictation::abandon_now(&app.state::<Dictation>());
        None
    };
    Ok(Submitted {
        kind,
        heard: true,
        id,
        text,
        raw,
        delivery,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limits() -> Limits {
        Limits {
            max_seconds: 60,
            max_body_bytes: 10_000_000,
        }
    }

    #[test]
    fn the_limits_come_from_the_config_and_are_required() {
        let config = serde_json::json!({"max_capture_seconds": 90, "max_body_bytes": 123456});
        assert_eq!(
            parse_limits(&config),
            Ok(Limits {
                max_seconds: 90,
                max_body_bytes: 123456
            })
        );
        assert!(parse_limits(&serde_json::json!({"max_capture_seconds": 90})).is_err());
        assert!(
            parse_limits(&serde_json::json!({"max_capture_seconds": 0, "max_body_bytes": 5}))
                .is_err()
        );
    }

    #[test]
    fn a_second_of_16khz_mono_16bit_is_32000_bytes() {
        assert_eq!(duration_ms(32_000), 1000);
        assert_eq!(duration_ms(0), 0);
    }

    #[test]
    fn a_recording_over_the_configured_length_is_refused_before_it_is_sent() {
        let ok = vec![0u8; 32_000 * 60];
        assert!(check_fits(ok.len(), limits()).is_ok());
        let over = 32_000 * 61;
        assert!(check_fits(over, limits()).unwrap_err().contains("60s"));
    }

    #[test]
    fn an_empty_or_odd_sized_recording_is_refused() {
        assert!(check_fits(0, limits()).is_err());
        assert!(check_fits(3, limits()).is_err());
    }

    #[test]
    fn a_body_over_the_byte_limit_is_refused() {
        let tight = Limits {
            max_seconds: 60,
            max_body_bytes: 1000,
        };
        assert!(check_fits(1000, tight).is_err());
        assert!(check_fits(900, tight).is_ok());
    }

    #[test]
    fn the_wav_header_describes_the_pcm_it_wraps() {
        let pcm = vec![1u8, 0, 2, 0, 3, 0];
        let wav = wav_frame(&pcm);
        assert_eq!(wav.len(), 44 + pcm.len());
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36 + 6);
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1);
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1);
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 32_000);
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 6);
        assert_eq!(&wav[44..], &pcm[..]);
    }

    #[test]
    fn the_url_carries_the_kind_and_the_duration() {
        assert_eq!(
            capture_url(Kind::Memo, 1500),
            "http://127.0.0.1:8791/voice/capture?kind=memo&duration_ms=1500&format=wav"
        );
        assert!(capture_url(Kind::Dictation, 1).contains("kind=dictation"));
    }

    #[test]
    fn a_cleaned_answer_is_not_raw_and_every_other_state_is() {
        let answer = |state: &str| format!(r#"{{"id": 7, "text": "hello", "state": "{state}"}}"#);
        let raw_of = |state: &str| match parse_capture(200, &answer(state)).unwrap() {
            Heard::Text { raw, .. } => raw,
            Heard::Nothing => panic!("expected text"),
        };
        assert!(!raw_of("cleaned"));
        assert!(raw_of("raw"));
        assert!(raw_of("shrunk"));
    }

    #[test]
    fn silence_and_refusals_are_told_apart() {
        assert_eq!(parse_capture(204, ""), Ok(Heard::Nothing));
        assert!(parse_capture(413, "").unwrap_err().contains("413"));
        assert!(parse_capture(200, "not json").is_err());
        assert!(parse_capture(200, r#"{"id":1}"#).is_err());
    }

    #[test]
    fn only_recording_shows_the_recording_icon() {
        assert!(tray_view(Phase::Recording).recording);
        assert!(!tray_view(Phase::Idle).recording);
        assert!(!tray_view(Phase::Transcribing).recording);
        assert_ne!(
            tray_view(Phase::Idle).tooltip,
            tray_view(Phase::Recording).tooltip
        );
    }

    #[test]
    fn the_recording_icon_is_a_filled_disc_with_clear_corners() {
        let rgba = recording_rgba(32);
        assert_eq!(rgba.len(), 32 * 32 * 4);
        assert_eq!(rgba[3], 0, "the corner is transparent");
        let middle = ((16 * 32) + 16) * 4;
        assert_eq!(rgba[middle + 3], 0xFF, "the centre is opaque");
    }

    #[test]
    fn the_report_keeps_the_last_registration_only() {
        let report = HotkeyReport::default();
        assert!(report.current().is_empty());
        report.replace(vec![HotkeyFailure {
            role: "memo",
            chord: "Ctrl+Alt+M".into(),
            reason: "taken".into(),
        }]);
        assert_eq!(report.current().len(), 1);
        report.replace(Vec::new());
        assert!(report.current().is_empty());
    }
}
