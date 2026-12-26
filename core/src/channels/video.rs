//! What an inbound video becomes for a turn: a few stamped frames and the transcript of its audio,
//! both made on this machine by the owner's own `ffmpeg` and `ffprobe` (never bundled).
//! Configured by `~/.nucleos/video.yaml`; an absent file means the defaults and a `PATH` lookup.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use serde::Deserialize;

use crate::execution::runner::Attachment;
use crate::transcribe::Transcriber;

/// A frame is taken as a new scene above this `scene` score.
const SCENE_THRESHOLD: f64 = 0.3;
/// Longest side of a frame, in pixels.
const FRAME_SIDE: u32 = 768;
/// Keeps ffmpeg on the one local file: a crafted "video" may be a playlist naming other places.
const PROTOCOLS: &str = "file";

/// `~/.nucleos/video.yaml`. The programs named here are spawned by the daemon.
#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct VideoConfig {
    pub ffmpeg: String,
    pub ffprobe: String,
    /// Frames per video, further limited by the image room left in the turn.
    pub max_frames: usize,
    /// Only this much of a longer video is sampled and transcribed.
    pub max_seconds: u64,
    /// For all the `ffmpeg`/`ffprobe` runs of one video together.
    pub timeout_seconds: u64,
}

impl Default for VideoConfig {
    fn default() -> Self {
        Self {
            ffmpeg: "ffmpeg".to_string(),
            ffprobe: "ffprobe".to_string(),
            max_frames: 8,
            max_seconds: 600,
            timeout_seconds: 120,
        }
    }
}

/// Absent, unreadable or malformed -> defaults (with a warning for the last two); never an error.
pub fn load_video_config(path: &Path) -> VideoConfig {
    if !path.exists() {
        return VideoConfig::default();
    }
    let parsed = std::fs::read_to_string(path)
        .map_err(|error| error.to_string())
        .and_then(|text| {
            serde_yaml::from_str::<VideoConfig>(&text).map_err(|error| error.to_string())
        });
    parsed.unwrap_or_else(|error| {
        tracing::warn!(%error, path = %path.display(), "video config: unusable; using the defaults");
        VideoConfig::default()
    })
}

fn machine_video_config() -> VideoConfig {
    crate::machine_config::root()
        .map(|root| load_video_config(&root.join(crate::machine_config::VIDEO_FILE)))
        .unwrap_or_default()
}

#[derive(Debug, Clone, Default)]
pub struct ToolOutput {
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolError {
    Missing,
    Timeout,
    Failed(String),
}

/// Runs one media program. A trait so that tests need no `ffmpeg`.
#[async_trait::async_trait]
pub trait MediaRunner: Send + Sync {
    async fn run(
        &self,
        program: &str,
        args: &[OsString],
        timeout: Duration,
    ) -> Result<ToolOutput, ToolError>;
}

/// The real runner: a child process, arguments as a vector (no shell), killed on timeout.
pub struct ChildRunner;

#[async_trait::async_trait]
impl MediaRunner for ChildRunner {
    async fn run(
        &self,
        program: &str,
        args: &[OsString],
        timeout: Duration,
    ) -> Result<ToolOutput, ToolError> {
        let child = tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => ToolError::Missing,
                _ => ToolError::Failed(error.to_string()),
            })?;
        // Dropping the wait on timeout drops the child, and `kill_on_drop` kills it.
        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Err(_) => Err(ToolError::Timeout),
            Ok(Err(error)) => Err(ToolError::Failed(error.to_string())),
            Ok(Ok(output)) => Ok(ToolOutput {
                success: output.status.success(),
                stdout: output.stdout,
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            }),
        }
    }
}

/// What processing needs from outside. `config: None` reads `video.yaml` when a video arrives.
pub struct Tools<'a> {
    pub runner: &'a dyn MediaRunner,
    pub config: Option<VideoConfig>,
}

impl Tools<'static> {
    pub fn machine() -> Self {
        Self {
            runner: &ChildRunner,
            config: None,
        }
    }
}

/// What one video adds to the turn.
#[derive(Debug, Default)]
pub struct VideoInput {
    /// Lines for the turn text, in order.
    pub lines: Vec<String>,
    /// The frames, in the order the lines number them.
    pub images: Vec<Attachment>,
    /// True when `lines` carries a transcript.
    pub transcribed: bool,
}

struct Probe {
    /// Seconds; `None` when the container does not say.
    duration: Option<f64>,
    width: u64,
    height: u64,
    has_audio: bool,
}

/// A directory for the frames and the WAV, removed with its contents on drop.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> std::io::Result<Self> {
        use std::hash::{BuildHasher, Hasher};
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nonce = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let path = std::env::temp_dir().join(format!(
            "nucleos-video-{}-{}-{nonce:x}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        // Only the Unix line below mutates it.
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if let Err(error) = std::fs::remove_dir_all(&self.0) {
            tracing::warn!(%error, path = %self.0.display(), "video: temporary files not removed");
        }
    }
}

/// One video's runs, sharing one deadline.
struct Session<'a> {
    runner: &'a dyn MediaRunner,
    config: VideoConfig,
    source: &'a Path,
    deadline: tokio::time::Instant,
}

impl Session<'_> {
    async fn run(&self, program: &str, args: Vec<OsString>) -> Result<ToolOutput, String> {
        let name = if program == self.config.ffprobe {
            "ffprobe"
        } else {
            "ffmpeg"
        };
        let left = self
            .deadline
            .saturating_duration_since(tokio::time::Instant::now());
        let outcome = if left.is_zero() {
            Err(ToolError::Timeout)
        } else {
            self.runner.run(program, &args, left).await
        };
        outcome.map_err(|error| match error {
            ToolError::Missing => format!("{name} was not found"),
            ToolError::Timeout => format!("{name} timed out"),
            ToolError::Failed(error) => format!("{name} could not run: {error}"),
        })
    }

    /// `ffmpeg <before> -i <source> <after>`.
    async fn ffmpeg(&self, before: &[&str], after: Vec<OsString>) -> Result<ToolOutput, String> {
        let mut args = os_args(&["-nostdin", "-hide_banner", "-nostats", "-y"]);
        args.extend(os_args(&["-protocol_whitelist", PROTOCOLS]));
        args.extend(os_args(before));
        args.push("-i".into());
        args.push(self.source.into());
        args.extend(after);
        self.run(&self.config.ffmpeg, args).await
    }

    async fn probe(&self) -> Result<Probe, String> {
        let mut args = os_args(&[
            "-v",
            "error",
            "-protocol_whitelist",
            PROTOCOLS,
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ]);
        args.push(self.source.into());
        let output = self.run(&self.config.ffprobe, args).await?;
        output
            .success
            .then(|| parse_probe(&output.stdout))
            .flatten()
            .ok_or_else(|| "ffprobe found no readable video (corrupt file?)".to_string())
    }

    /// The instants where the picture changes, within the sampled span.
    async fn scene_cuts(&self) -> Result<Vec<f64>, String> {
        let span = self.config.max_seconds.to_string();
        let filter = format!("scale=320:-2,select=gt(scene\\,{SCENE_THRESHOLD}),showinfo");
        let mut after = os_args(&["-t", &span, "-an", "-sn", "-vf", &filter]);
        after.extend(os_args(&["-f", "null", "-"]));
        let output = self.ffmpeg(&[], after).await?;
        // A failed detection is no cuts: the uniform fallback still gets frames.
        Ok(if output.success {
            parse_showinfo(&output.stderr)
        } else {
            Vec::new()
        })
    }

    /// The JPEG at `at` seconds, or `None` when there is no picture there.
    async fn frame(&self, at: f64, target: &Path) -> Result<Option<Vec<u8>>, String> {
        let at = format!("{at:.3}");
        let filter = format!(
            "scale=w='min({FRAME_SIDE},iw)':h='min({FRAME_SIDE},ih)':\
             force_original_aspect_ratio=decrease,format=yuvj420p"
        );
        let mut after = os_args(&["-frames:v", "1", "-an", "-vf", &filter, "-q:v", "3"]);
        after.push(target.into());
        let output = self.ffmpeg(&["-v", "error", "-ss", &at], after).await?;
        if !output.success {
            return Ok(None);
        }
        Ok(tokio::fs::read(target).await.ok().filter(|b| !b.is_empty()))
    }

    /// 16 kHz mono WAV of the sampled span; `Ok(None)` when ffmpeg could not extract it.
    async fn wav(&self, target: &Path) -> Result<Option<Vec<u8>>, String> {
        let span = self.config.max_seconds.to_string();
        let mut after = os_args(&["-t", &span, "-vn", "-ac", "1", "-ar", "16000"]);
        after.extend(os_args(&["-c:a", "pcm_s16le"]));
        after.push(target.into());
        let output = self.ffmpeg(&["-v", "error"], after).await?;
        if !output.success {
            return Ok(None);
        }
        Ok(tokio::fs::read(target).await.ok().filter(|b| !b.is_empty()))
    }
}

fn os_args(args: &[&str]) -> Vec<OsString> {
    args.iter().map(OsString::from).collect()
}

fn parse_probe(stdout: &[u8]) -> Option<Probe> {
    let json: serde_json::Value = serde_json::from_slice(stdout).ok()?;
    let streams = json["streams"].as_array()?;
    // Cover art is a "video" stream too.
    let video = streams
        .iter()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)?;
    Some(Probe {
        duration: json["format"]["duration"]
            .as_str()
            .and_then(|d| d.parse::<f64>().ok())
            .filter(|d| d.is_finite() && *d > 0.0),
        width: video["width"].as_u64().unwrap_or(0),
        height: video["height"].as_u64().unwrap_or(0),
        has_audio: streams.iter().any(|s| s["codec_type"] == "audio"),
    })
}

fn parse_showinfo(stderr: &str) -> Vec<f64> {
    stderr
        .lines()
        .filter(|line| line.contains("showinfo"))
        .filter_map(|line| line.split_once("pts_time:"))
        .filter_map(|(_, rest)| rest.split_whitespace().next()?.parse::<f64>().ok())
        .filter(|t| t.is_finite() && *t >= 0.0)
        .collect()
}

/// Up to `count` instants: the opening and the scene changes, spread over all of them; or evenly
/// spaced over `span` when the changes are fewer than half the frames wanted.
fn pick_instants(cuts: &[f64], span: Option<f64>, count: usize) -> Vec<f64> {
    let mut scenes = vec![0.0];
    scenes.extend(cuts.iter().copied().filter(|t| *t > 0.0));
    if scenes.len() > 1 && scenes.len() >= count.div_ceil(2) {
        if scenes.len() <= count {
            return scenes;
        }
        let last = scenes.len() - 1;
        let gaps = count.saturating_sub(1).max(1);
        return (0..count).map(|i| scenes[i * last / gaps]).collect();
    }
    match span {
        Some(span) => (0..count)
            .map(|i| (i as f64 + 0.5) * span / count as f64)
            .collect(),
        None => vec![0.0],
    }
}

/// Frames and transcript of the video at `source`. `images_in_turn` is how many images the turn
/// already holds. The error is the reason the video is refused.
pub async fn process(
    tools: &Tools<'_>,
    source: &Path,
    images_in_turn: usize,
    transcriber: Option<&dyn Transcriber>,
) -> Result<VideoInput, String> {
    let config = tools.config.clone().unwrap_or_else(machine_video_config);
    let session = Session {
        runner: tools.runner,
        source,
        deadline: tokio::time::Instant::now() + Duration::from_secs(config.timeout_seconds),
        config,
    };
    let probe = session.probe().await?;
    let max_seconds = session.config.max_seconds;
    let too_long = probe.duration.is_some_and(|d| d > max_seconds as f64);
    let span = probe.duration.map(|d| d.min(max_seconds as f64));

    let mut input = VideoInput::default();
    let length = probe
        .duration
        .map_or("unknown length".to_string(), |d| format!("{d:.1}s"));
    input
        .lines
        .push(format!("video: {length}, {}x{}", probe.width, probe.height));
    if too_long {
        input.lines.push(format!(
            "the video is longer than {max_seconds}s: only the first {max_seconds}s were used"
        ));
    }

    let scratch = Scratch::new().map_err(|error| format!("no temporary directory: {error}"))?;
    let room = crate::assistant::MAX_IMAGES.saturating_sub(images_in_turn);
    let count = session.config.max_frames.min(room);
    if count == 0 {
        input.lines.push(if room == 0 {
            "no video frames: the turn already holds as many images as it can".to_string()
        } else {
            "no video frames: max_frames is 0".to_string()
        });
    } else {
        // Scene detection decodes everything, so a long video is only sampled.
        let cuts = if too_long {
            Vec::new()
        } else {
            session.scene_cuts().await?
        };
        let mut stamps = Vec::new();
        for (index, at) in pick_instants(&cuts, span, count).into_iter().enumerate() {
            let target = scratch.0.join(format!("frame{index}.jpg"));
            let Some(jpeg) = session.frame(at, &target).await? else {
                continue;
            };
            let data = base64::engine::general_purpose::STANDARD.encode(&jpeg);
            if data.len() > crate::assistant::MAX_IMAGE_CHARS {
                continue;
            }
            input.images.push(Attachment {
                media_type: "image/jpeg".to_string(),
                data,
            });
            let number = images_in_turn + input.images.len();
            stamps.push(format!("image {number}: t={at:.1}s"));
        }
        if stamps.is_empty() {
            return Err("no frame could be read (corrupt file?)".to_string());
        }
        input
            .lines
            .push(format!("video frames: {}", stamps.join(", ")));
    }

    if !probe.has_audio {
        input.lines.push("the video has no audio".to_string());
    } else if let Some(transcriber) = transcriber {
        let target = scratch.0.join("audio.wav");
        let heard = match session.wav(&target).await? {
            Some(wav) => {
                let duration = Duration::from_secs_f64(span.unwrap_or(0.0));
                transcriber.transcribe(&wav, "wav", duration).await.ok()
            }
            None => None,
        };
        match heard.as_deref().map(str::trim) {
            Some("") => input
                .lines
                .push("no speech was heard in the video's audio".to_string()),
            Some(text) => {
                input.transcribed = true;
                input
                    .lines
                    .push(format!("transcript of the video's audio:\n{text}"));
            }
            None => input
                .lines
                .push("transcript missing: the audio could not be transcribed".to_string()),
        }
    } else {
        input
            .lines
            .push("transcript missing: no transcriber is configured".to_string());
    }
    Ok(input)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use chrono::Utc;

    use super::*;
    use crate::channels::contract::InPart;
    use crate::channels::media::{TurnInput, store, to_turn_input_with};
    use crate::state::AppState;
    use crate::transcribe::FakeTranscriber;

    #[derive(Default)]
    struct Fake {
        duration: &'static str,
        audio: bool,
        cuts: Vec<f64>,
        fails: Option<ToolError>,
        calls: Mutex<Vec<Vec<String>>>,
    }

    impl Fake {
        fn new(duration: &'static str) -> Self {
            Self {
                duration,
                audio: true,
                ..Self::default()
            }
        }
    }

    #[async_trait::async_trait]
    impl MediaRunner for Fake {
        async fn run(
            &self,
            program: &str,
            args: &[OsString],
            _timeout: Duration,
        ) -> Result<ToolOutput, ToolError> {
            let args: Vec<String> = args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            self.calls.lock().unwrap().push(args.clone());
            if let Some(error) = &self.fails {
                return Err(error.clone());
            }
            let mut output = ToolOutput {
                success: true,
                ..ToolOutput::default()
            };
            if program == "ffprobe" {
                let audio = if self.audio {
                    r#",{"codec_type":"audio"}"#
                } else {
                    ""
                };
                output.stdout = format!(
                    r#"{{"streams":[{{"codec_type":"video","width":1920,"height":1080}}{audio}],"format":{{"duration":"{}"}}}}"#,
                    self.duration
                )
                .into_bytes();
            } else if args.last().is_some_and(|a| a == "-") {
                output.stderr = self
                    .cuts
                    .iter()
                    .map(|t| format!("[Parsed_showinfo_2 @ 0x1] n:0 pts_time:{t} \n"))
                    .collect();
            } else {
                std::fs::write(args.last().unwrap(), b"bytes").unwrap();
            }
            Ok(output)
        }
    }

    async fn state_with_root() -> (AppState, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::files::ensure_root(dir.path()).unwrap();
        let mut state = crate::channels::testkit::state().await;
        state.files_root = Some(root);
        (state, dir)
    }

    fn with_transcriber(state: &mut AppState, text: &str) {
        state.voice = Arc::new(crate::integrations::voice::VoiceRuntime {
            transcriber: Some(Arc::new(FakeTranscriber::returning(text))),
            ..Default::default()
        });
    }

    async fn video_part(state: &AppState) -> InPart {
        let media = store(state, "fake", "video/mp4", b"mp4", Utc::now())
            .await
            .unwrap();
        InPart::Video {
            media,
            mime: Some("video/mp4".into()),
            duration_ms: None,
            caption: Some("look".into()),
            name: None,
        }
    }

    async fn image_part(state: &AppState) -> InPart {
        let media = store(state, "fake", "image/png", b"png", Utc::now())
            .await
            .unwrap();
        InPart::Image {
            media,
            caption: None,
        }
    }

    async fn turn(state: &AppState, parts: &[InPart], fake: &Fake) -> TurnInput {
        let tools = Tools {
            runner: fake,
            config: Some(VideoConfig::default()),
        };
        to_turn_input_with(state, "fake", parts, &tools).await
    }

    #[tokio::test]
    async fn frames_are_stamped_capped_and_the_transcript_follows() {
        let (mut state, _dir) = state_with_root().await;
        with_transcriber(&mut state, "  hello there  ");
        let parts = [video_part(&state).await];
        let input = turn(&state, &parts, &Fake::new("60.0")).await;
        assert_eq!(input.images.len(), crate::assistant::MAX_IMAGES);
        assert!(input.text.starts_with("look\nvideo at "), "{}", input.text);
        assert!(input.text.contains("image 1: t=6.0s"), "{}", input.text);
        assert!(input.text.contains("image 5: t=54.0s"), "{}", input.text);
        assert!(
            input
                .text
                .ends_with("transcript of the video's audio:\nhello there")
        );
        assert!(input.transcribed && input.non_text && input.refused.is_empty());
    }

    #[tokio::test]
    async fn frames_follow_the_scene_changes() {
        let (state, _dir) = state_with_root().await;
        let mut fake = Fake::new("60.0");
        fake.cuts = vec![12.4, 30.0, 41.5];
        let parts = [video_part(&state).await];
        let input = turn(&state, &parts, &fake).await;
        assert_eq!(input.images.len(), 4);
        assert!(
            input
                .text
                .contains("image 2: t=12.4s, image 3: t=30.0s, image 4: t=41.5s"),
            "{}",
            input.text
        );
    }

    #[tokio::test]
    async fn images_share_the_room_with_frames() {
        let (state, _dir) = state_with_root().await;
        let mut parts = vec![image_part(&state).await, image_part(&state).await];
        parts.push(video_part(&state).await);
        parts.push(image_part(&state).await);
        let input = turn(&state, &parts, &Fake::new("30.0")).await;
        assert_eq!(input.images.len(), crate::assistant::MAX_IMAGES);
        assert!(input.text.contains("image 3: t="), "{}", input.text);
        assert!(!input.text.contains("image 6:"), "{}", input.text);
        // The image after the video found the turn full.
        assert!(input.text.contains("\nfile at "), "{}", input.text);
    }

    #[tokio::test]
    async fn a_full_turn_gets_no_frames_and_says_so() {
        let (state, _dir) = state_with_root().await;
        let mut parts = Vec::new();
        for _ in 0..crate::assistant::MAX_IMAGES {
            parts.push(image_part(&state).await);
        }
        parts.push(video_part(&state).await);
        let input = turn(&state, &parts, &Fake::new("30.0")).await;
        assert_eq!(input.images.len(), crate::assistant::MAX_IMAGES);
        assert!(input.text.contains("no video frames"), "{}", input.text);
        assert!(input.refused.is_empty());
    }

    #[tokio::test]
    async fn no_transcriber_is_said_and_no_audio_is_not_an_error() {
        let (state, _dir) = state_with_root().await;
        let parts = [video_part(&state).await];
        let input = turn(&state, &parts, &Fake::new("30.0")).await;
        assert!(
            input
                .text
                .contains("transcript missing: no transcriber is configured"),
            "{}",
            input.text
        );
        assert!(!input.images.is_empty() && !input.transcribed);

        let mut silent = Fake::new("30.0");
        silent.audio = false;
        let input = turn(&state, &parts, &silent).await;
        assert!(input.text.contains("the video has no audio"));
        assert!(input.refused.is_empty());
    }

    #[tokio::test]
    async fn a_long_video_is_sampled_without_scene_detection() {
        let (state, _dir) = state_with_root().await;
        let fake = Fake::new("1200.0");
        let parts = [video_part(&state).await];
        let input = turn(&state, &parts, &fake).await;
        assert!(input.text.contains("only the first 600s"), "{}", input.text);
        assert!(input.text.contains("t=540.0s"), "{}", input.text);
        let calls = fake.calls.lock().unwrap();
        assert!(!calls.iter().any(|c| c.last().is_some_and(|a| a == "-")));
    }

    #[tokio::test]
    async fn missing_or_slow_programs_refuse_the_video_with_a_reason() {
        let (state, _dir) = state_with_root().await;
        let parts = [video_part(&state).await, InPart::Text { text: "hi".into() }];
        for (error, reason) in [
            (ToolError::Missing, "ffprobe was not found"),
            (ToolError::Timeout, "ffprobe timed out"),
        ] {
            let mut fake = Fake::new("30.0");
            fake.fails = Some(error);
            let input = turn(&state, &parts, &fake).await;
            assert_eq!(input.refused, vec!["video".to_string()]);
            assert!(input.images.is_empty());
            assert!(input.text.contains(reason), "{}", input.text);
            assert!(input.text.ends_with("\nhi"), "{}", input.text);
        }
    }

    #[test]
    fn absent_and_partial_configs_take_the_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("video.yaml");
        assert_eq!(load_video_config(&path), VideoConfig::default());
        std::fs::write(&path, "max_frames: 3\n").unwrap();
        assert_eq!(
            load_video_config(&path),
            VideoConfig {
                max_frames: 3,
                ..VideoConfig::default()
            }
        );
    }
}
