//! §spec pilar-de-voz
//!
//! The núcleo↔TTS boundary: where text becomes audio, and where a third-party program is given a
//! chance to misbehave.
//!
//! The mirror of `transcribe.rs`: a trait, a real implementation that spawns an operator-configured
//! program, and a fake for tests. It keeps `voice.rs` ignorant of processes and deadlines.
//! `HttpSpeaker` (Voicebox, HTTP on loopback) is a second `impl` of the same trait.
//!
//! Unlike `transcribe.rs` (audio path as the last ARGUMENT), the text goes on STDIN: a model's
//! answer is unbounded and Windows caps a command line at about 32k characters, and Piper reads
//! text from stdin and writes a WAV to stdout when given `-f -`.
//!
//! Every guard is copied exactly: whitespace splitting with quotes honoured (the SAME
//! `split_command`), a deadline that scales with the work, an output ceiling that ERRORS rather
//! than clips, and `kill_on_drop` so an abandoned request leaves no process behind.
//!
//! `CommandSpeaker` pays ~2.8 s of fixed cost per spawn (loading a 63 MB voice) and `speakable`
//! hands out one SENTENCE at a time, so a conversation should use `HttpSpeaker`; `CommandSpeaker`
//! stays for engines that are plain binaries.

use async_trait::async_trait;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

/// Floor for any synthesis, however short the text.
///
/// Half the transcriber's minute: a Piper voice is tens of megabytes against whisper's gigabytes,
/// so this only has to survive a cold process start on a busy laptop.
const MIN_DEADLINE: Duration = Duration::from_secs(30);

/// Characters per second the engine is assumed to manage, wall clock, at its very worst.
///
/// Slack by two orders of magnitude on purpose (Piper on CPU is thousands of characters a second):
/// this is the point at which an engine is declared wedged rather than slow.
const CHARS_PER_SECOND_FLOOR: u64 = 20;

/// Audio bytes accepted from one utterance before the engine is treated as broken.
///
/// Sixteen megabytes is about six minutes of 22 kHz mono PCM, against a unit of ~twenty seconds.
const MAX_AUDIO_BYTES: usize = 16 << 20;

/// Longest run of text handed to the engine as one unit.
///
/// Bounds the deadline and the TIME TO FIRST SOUND (a pause that would otherwise grow with the
/// answer). Roughly twenty seconds of speech.
pub const MAX_SPEAK_CHARS: usize = 320;

/// PURE: how long synthesising `chars` characters may take before the engine is considered wedged.
///
/// Scales like `transcribe::deadline_for`: a flat deadline is wrong for the long case and fails
/// identically on every retry.
pub fn deadline_for_text(chars: usize) -> Duration {
    MIN_DEADLINE.max(Duration::from_secs(chars as u64 / CHARS_PER_SECOND_FLOOR))
}

/// Text becoming audio. Implementors own the mechanics; callers own the meaning.
#[async_trait]
pub trait Speaker: Send + Sync {
    /// Returns a self-contained audio file (WAV from `CommandSpeaker`, which a browser plays
    /// without being told a sample rate).
    ///
    /// Takes `&str`: what counts as one unit of speech is `speakable`'s decision.
    async fn speak(&self, text: &str) -> std::io::Result<Vec<u8>>;
}

/// PURE: the units of `text` that are ready to be spoken, in order.
///
/// The whole of the streaming design, pure on purpose.
///
/// `finished` is load-bearing: while a CLI turn streams, its last sentence is HALF WRITTEN, so a
/// trailing piece with no terminator is withheld unless the turn is over.
///
/// The terminator set is `chunk_transcript`'s; an over-long run with no full stop is cut by
/// `voice::split_oversized` rather than held whole.
pub fn speakable(text: &str, finished: bool) -> Vec<String> {
    let mut pieces: Vec<&str> = text.split_inclusive(['.', '!', '?', '\n']).collect();

    // `split_inclusive` keeps the terminator, so "ends with one" is exactly "is complete"; text
    // ending ON a terminator has no trailing fragment, hence a check and not an unconditional pop.
    if !finished
        && let Some(last) = pieces.last()
        && !last.trim_end().ends_with(['.', '!', '?'])
    {
        pieces.pop();
    }

    let mut units = Vec::new();
    for piece in pieces {
        if piece.trim().is_empty() {
            continue;
        }
        for part in crate::integrations::voice::split_oversized(piece, MAX_SPEAK_CHARS) {
            let part = part.trim();
            // A whitespace-only side of a cut is dropped: an engine handed "" errors or emits a click.
            if !part.is_empty() {
                units.push(part.to_string());
            }
        }
    }
    units
}

/// Speaks by spawning the command named in `~/.nucleos/voice.yaml`.
///
/// Spawned rather than embedded: a heavy native dependency (CUDA under the pinned GNU/MinGW host)
/// would be fused into the núcleo against the module map.
pub struct CommandSpeaker {
    command: String,
}

impl CommandSpeaker {
    pub fn new(command: String) -> Self {
        Self { command }
    }
}

#[async_trait]
impl Speaker for CommandSpeaker {
    async fn speak(&self, text: &str) -> std::io::Result<Vec<u8>> {
        let tokens = crate::transcribe::split_command(&self.command);
        let (program, args) = tokens.split_first().ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "no speak command configured",
            )
        })?;

        // Refused before spawning: an engine handed nothing tends to succeed with a zero-length file.
        if text.trim().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "nothing to speak",
            ));
        }

        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            // An abandoned request kills the engine. Barge-in ABANDONS synthesis by design, so this
            // is the ordinary path.
            .kill_on_drop(true);

        let mut child = command.spawn()?;
        let mut stdin = child
            .stdin
            .take()
            .expect("stdin was piped when the command was configured");
        let stdout = child
            .stdout
            .take()
            .expect("stdout was piped when the command was configured");

        let owned = text.to_string();
        // Written from its own task, concurrently with the read below: that is a correctness
        // requirement. An engine emitting audio before reading all input fills the stdout pipe, and
        // a sequential write-then-read would then deadlock on long inputs.
        let writing = tokio::spawn(async move {
            let result = stdin.write_all(owned.as_bytes()).await;
            // EOF tells the engine the text is over; `stdin` is dropped explicitly so the pipe closes now.
            drop(stdin);
            result
        });

        let deadline = deadline_for_text(text.chars().count());
        let collected = tokio::time::timeout(deadline, async move {
            let mut audio = Vec::new();
            // One byte past the ceiling proves a breach; reading no further bounds memory.
            stdout
                .take(MAX_AUDIO_BYTES as u64 + 1)
                .read_to_end(&mut audio)
                .await?;
            let status = child.wait().await?;
            Ok::<_, std::io::Error>((audio, status))
        })
        .await;

        let (audio, status) = match collected {
            Ok(Ok(pair)) => pair,
            Ok(Err(error)) => return Err(error),
            Err(_elapsed) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "speaker gave up after {}s for {} characters",
                        deadline.as_secs(),
                        text.chars().count()
                    ),
                ));
            }
        };

        // Awaited AFTER the read. A write error is reported only if the read did not explain the
        // failure better: an early exit shows as a broken pipe, but the exit status is the cause.
        let write_failed = match writing.await {
            Ok(Ok(())) => None,
            Ok(Err(error)) => Some(error),
            Err(join) => Some(std::io::Error::other(format!(
                "the task writing to the speaker panicked: {join}"
            ))),
        };

        if audio.len() > MAX_AUDIO_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("speaker produced more than {MAX_AUDIO_BYTES} bytes"),
            ));
        }
        if !status.success() {
            return Err(std::io::Error::other(format!(
                "speaker exited with {status}"
            )));
        }
        if let Some(error) = write_failed {
            return Err(error);
        }
        // A success with no audio is the likely failure: an engine given a missing model path prints
        // to stderr (`null` here) and exits 0 having written nothing.
        if audio.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the speaker produced no audio",
            ));
        }

        Ok(audio)
    }
}

/// Speaks by asking a resident engine over loopback.
///
/// Shaped like `runner.rs`'s `OllamaRunner`, not `sidecar.rs`'s supervised children: a base URL in
/// configuration, loopback, and **no supervision** (a service the operator runs). For the same
/// reason `health.rs` does not probe it; it probes programs this daemon spawns.
///
/// The contract is Piper's HTTP server: `POST {base}/synthesize` with `{"text": …}`, WAV back.
pub struct HttpSpeaker {
    base_url: String,
    /// Built once and held, so a conversation's sentences reuse connections.
    client: reqwest::Client,
}

impl HttpSpeaker {
    pub fn new(base_url: String) -> Self {
        Self {
            // Trailing slashes are trimmed: `{base}/synthesize` would yield `//synthesize`, which
            // some servers 404.
            base_url: base_url.trim().trim_end_matches('/').to_string(),
            client: reqwest::Client::new(),
        }
    }
}

#[async_trait]
impl Speaker for HttpSpeaker {
    async fn speak(&self, text: &str) -> std::io::Result<Vec<u8>> {
        if text.trim().is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "nothing to speak",
            ));
        }

        let response = self
            .client
            .post(format!("{}/synthesize", self.base_url))
            .json(&serde_json::json!({ "text": text }))
            // The same scaling deadline the spawning path uses.
            .timeout(deadline_for_text(text.chars().count()))
            .send()
            .await
            .map_err(|error| {
                // `ConnectionRefused`, not `Other`: the server simply is not running. `voice.rs`
                // turns it into a 502.
                std::io::Error::new(
                    std::io::ErrorKind::ConnectionRefused,
                    format!("could not reach the speaker at {}: {error}", self.base_url),
                )
            })?;

        let status = response.status();
        if !status.is_success() {
            return Err(std::io::Error::other(format!(
                "the speaker answered {status}"
            )));
        }

        let audio = response.bytes().await.map_err(|error| {
            std::io::Error::other(format!("the speaker's answer broke: {error}"))
        })?;

        // The same two guards as the spawning path: a server may answer 200 with an error page, or
        // with nothing when the model failed to load.
        if audio.len() > MAX_AUDIO_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("speaker produced more than {MAX_AUDIO_BYTES} bytes"),
            ));
        }
        if audio.is_empty() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "the speaker produced no audio",
            ));
        }

        Ok(audio.to_vec())
    }
}

/// What a `FakeSpeaker` will do when asked.
#[cfg(any(test, feature = "testkit"))]
pub enum FakeOutcome {
    Audio(Vec<u8>),
    Failure(std::io::ErrorKind, String),
}

/// A speaker that answers from a script, so the voice domain can be tested without a TTS engine.
///
/// `#[cfg(test)]`, like `FakeTranscriber`: the daemon must not ship something that fabricates audio.
#[cfg(any(test, feature = "testkit"))]
pub struct FakeSpeaker {
    outcome: FakeOutcome,
    /// Simulated synthesis time, for tests about what happens WHILE synthesis runs.
    delay: Duration,
    calls: std::sync::atomic::AtomicUsize,
    said: std::sync::Mutex<Vec<String>>,
}

#[cfg(any(test, feature = "testkit"))]
impl FakeSpeaker {
    pub fn returning(audio: &[u8]) -> Self {
        Self {
            outcome: FakeOutcome::Audio(audio.to_vec()),
            delay: Duration::ZERO,
            calls: std::sync::atomic::AtomicUsize::new(0),
            said: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn failing(kind: std::io::ErrorKind, message: &str) -> Self {
        Self {
            outcome: FakeOutcome::Failure(kind, message.to_string()),
            delay: Duration::ZERO,
            calls: std::sync::atomic::AtomicUsize::new(0),
            said: std::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn calls(&self) -> usize {
        self.calls.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Every text handed to this speaker, in order.
    pub fn said(&self) -> Vec<String> {
        self.said.lock().unwrap().clone()
    }
}

#[cfg(any(test, feature = "testkit"))]
#[async_trait]
impl Speaker for FakeSpeaker {
    async fn speak(&self, text: &str) -> std::io::Result<Vec<u8>> {
        self.calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.said.lock().unwrap().push(text.to_string());
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        match &self.outcome {
            FakeOutcome::Audio(audio) => Ok(audio.clone()),
            FakeOutcome::Failure(kind, message) => Err(std::io::Error::new(*kind, message.clone())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The streaming rule, stated as the test that would fail without it.
    ///
    /// A half-written second sentence must be withheld, or it would be spoken twice.
    #[test]
    fn a_half_written_sentence_waits_and_a_finished_one_does_not() {
        let streaming = speakable("Olá. Como es", false);
        assert_eq!(streaming, vec!["Olá."]);

        let done = speakable("Olá. Como es", true);
        assert_eq!(done, vec!["Olá.", "Como es"]);
    }

    /// Text ending exactly on a terminator has no trailing fragment, so nothing may be withheld.
    ///
    /// Catches an unconditional "drop the last piece while streaming".
    #[test]
    fn a_complete_last_sentence_is_spoken_while_the_turn_is_still_running() {
        assert_eq!(
            speakable("Está tudo a correr. O run acabou.", false),
            vec!["Está tudo a correr.", "O run acabou."]
        );
    }

    /// A wall of words with no full stop is cut, not held as one unit minutes long.
    #[test]
    fn an_over_long_run_with_no_terminator_is_cut_rather_than_held_whole() {
        let wall = "palavra ".repeat(200);
        let units = speakable(&wall, true);
        assert!(units.len() > 1, "expected the wall to be cut, got one unit");
        for unit in &units {
            assert!(
                unit.chars().count() <= MAX_SPEAK_CHARS,
                "a unit exceeded the ceiling: {} chars",
                unit.chars().count()
            );
        }
        // The cut may not lose text. Whitespace is normalised away by the trim, so words are compared.
        let spoken: Vec<&str> = units.iter().flat_map(|u| u.split_whitespace()).collect();
        assert_eq!(spoken.len(), 200);
    }

    /// Blank lines between paragraphs are dropped: an engine handed one clicks or errors.
    #[test]
    fn whitespace_between_sentences_produces_no_unit() {
        assert_eq!(
            speakable("Pronto.\n\n\nAcabou.", true),
            vec!["Pronto.", "Acabou."]
        );
    }

    /// A cut inside a multibyte character (Portuguese) must not panic; `split_oversized` indexes by
    /// `char_indices`.
    #[test]
    fn cutting_accented_text_never_lands_inside_a_character() {
        let accented = "ação ".repeat(300);
        let units = speakable(&accented, true);
        assert!(units.len() > 1);
        for unit in units {
            assert!(unit.contains("ação"));
        }
    }

    /// An empty answer is not a unit of speech; the endpoint must say "there is nothing".
    #[test]
    fn nothing_to_say_produces_nothing() {
        assert!(speakable("", true).is_empty());
        assert!(speakable("   \n  ", true).is_empty());
        assert!(speakable("Ainda a escrever", false).is_empty());
    }

    /// The deadline scales, and the floor holds for anything short.
    #[test]
    fn the_deadline_scales_with_the_text_and_never_falls_below_the_floor() {
        assert_eq!(deadline_for_text(0), MIN_DEADLINE);
        assert_eq!(deadline_for_text(MAX_SPEAK_CHARS), MIN_DEADLINE);
        // Long enough to exceed the floor: 20 chars/s means 30s of floor is 600 characters.
        assert!(deadline_for_text(60_000) > MIN_DEADLINE);
        assert_eq!(deadline_for_text(60_000), Duration::from_secs(3_000));
    }

    /// The engine is handed nothing and must not be spawned for it.
    #[tokio::test]
    async fn an_empty_utterance_is_refused_before_anything_is_spawned() {
        // A command that would fail loudly if run, so a spawn shows as a different error kind.
        let speaker = CommandSpeaker::new("no-such-program-anywhere".to_string());
        let error = speaker.speak("   ").await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }

    /// A trailing slash is trimmed: `{base}//synthesize` is 404'd by some servers.
    #[tokio::test]
    async fn a_trailing_slash_in_the_url_does_not_become_a_double_one() {
        for written in [
            "http://127.0.0.1:1",
            "http://127.0.0.1:1/",
            "  http://127.0.0.1:1///  ",
        ] {
            let speaker = HttpSpeaker::new(written.to_string());
            let error = speaker.speak("olá").await.unwrap_err();
            // Nothing listens on port 1, so the request is REFUSED, proving a URL was attempted.
            assert_eq!(
                error.kind(),
                std::io::ErrorKind::ConnectionRefused,
                "{written:?} produced {error}"
            );
            assert!(
                !error.to_string().contains("1//"),
                "{written:?} kept a double slash: {error}"
            );
        }
    }

    /// An engine that is not running reports it.
    #[tokio::test]
    async fn a_resident_engine_that_is_not_there_reports_a_refused_connection() {
        let speaker = HttpSpeaker::new("http://127.0.0.1:1".to_string());
        let error = speaker.speak("olá").await.unwrap_err();

        assert_eq!(error.kind(), std::io::ErrorKind::ConnectionRefused);
        // The address is in the message: "the speaker failed" with no port names nothing to check.
        assert!(error.to_string().contains("127.0.0.1:1"), "{error}");
    }

    /// Both implementations refuse an empty utterance without touching the network or a spawn.
    #[tokio::test]
    async fn neither_implementation_will_speak_nothing() {
        assert_eq!(
            HttpSpeaker::new("http://127.0.0.1:1".to_string())
                .speak("   ")
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
        assert_eq!(
            CommandSpeaker::new("no-such-program-anywhere".to_string())
                .speak("   ")
                .await
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidInput
        );
    }

    /// A command string with no program in it is a configuration error, not a crash.
    #[tokio::test]
    async fn an_empty_command_reports_rather_than_panics() {
        let speaker = CommandSpeaker::new("   ".to_string());
        let error = speaker.speak("olá").await.unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
    }
}
