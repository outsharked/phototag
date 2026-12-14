//! `POST /transcribe`: speech to subtitles through a whisper.cpp server.
//!
//! The body is a 16 kHz mono WAV (phototag-watch extracts it from the video with ffmpeg). It is
//! sent to whisper.cpp's `/inference` as `verbose_json`, so segments come with times; then
//! [`build`] removes what isn't speech and renders SubRip.
//!
//! Voice-activity detection on the whisper server keeps silence and music out, but whisper still
//! fills unclear sound (children in the background, wind) with its stock phrases: a home video
//! came back as " Thank you." twice, at full confidence and zero no-speech probability, so the
//! numbers can't catch it. Segments that are only such a phrase are dropped; a transcript left
//! empty means no speech. The cost: a lone, real "thank you" is lost too.

use std::time::Duration;

use anyhow::{bail, Context, Result};
use axum::{
    body::Bytes,
    extract::{Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use phototag_common::TranscribeResponse;
use serde::Deserialize;

use crate::AppState;

#[derive(Clone)]
pub struct WhisperClient {
    http: reqwest::Client,
    url: String,
}

#[derive(Debug, Deserialize)]
struct Verbose {
    #[serde(default)]
    segments: Vec<Segment>,
    #[serde(default)]
    detected_language: Option<String>,
    #[serde(default)]
    language: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct Segment {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

impl WhisperClient {
    pub fn new(base_url: &str, timeout: Duration) -> WhisperClient {
        WhisperClient {
            http: reqwest::Client::builder()
                .timeout(timeout)
                .build()
                .expect("building the whisper HTTP client"),
            url: format!("{}/inference", base_url.trim_end_matches('/')),
        }
    }

    pub async fn transcribe(&self, wav: Bytes) -> Result<TranscribeResponse> {
        let file = reqwest::multipart::Part::stream(reqwest::Body::from(wav))
            .file_name("audio.wav")
            .mime_str("audio/wav")?;
        let form = reqwest::multipart::Form::new()
            .part("file", file)
            .text("response_format", "verbose_json")
            // The server's default is English only; home videos may be in any language.
            .text("language", "auto")
            .text("temperature", "0.0");
        let response = self
            .http
            .post(&self.url)
            .multipart(form)
            .send()
            .await
            .with_context(|| format!("calling whisper at {}", self.url))?;
        let status = response.status();
        let body = response.text().await.context("reading whisper's reply")?;
        if !status.is_success() {
            bail!(
                "whisper answered {status}: {}",
                body.chars().take(300).collect::<String>()
            );
        }
        let verbose: Verbose = serde_json::from_str(&body).with_context(|| {
            format!(
                "parsing whisper's reply: {}",
                body.chars().take(300).collect::<String>()
            )
        })?;
        let language = verbose.detected_language.or(verbose.language);
        Ok(build(verbose.segments, language))
    }
}

/// Phrases whisper invents for sound it can't make out, compared after [`normalise`].
const FILLERS: &[&str] = &[
    "thank you",
    "thank you very much",
    "thanks",
    "thanks for watching",
    "thank you for watching",
    "thank you so much for watching",
    "please subscribe",
    "subscribe",
    "like and subscribe",
    "bye",
    "bye bye",
    "you",
    "so",
    "okay",
    "oh",
    "subtitles by the amara org community",
    "subtitles by",
    "transcription by castingwords",
];

/// Lowercase, letters, digits and single spaces only.
fn normalise(text: &str) -> String {
    let mut out = String::new();
    for word in text
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|w| !w.is_empty())
    {
        if !out.is_empty() {
            out.push(' ');
        }
        out.extend(
            word.chars()
                .filter(|c| *c != '\'')
                .flat_map(char::to_lowercase),
        );
    }
    out
}

/// Not speech: empty, a stock filler, or only a sound annotation (`[Music]`, `(laughs)`, `♪`).
fn is_noise(text: &str) -> bool {
    let t = text.trim();
    if t.is_empty() {
        return true;
    }
    let annotation = (t.starts_with('[') && t.ends_with(']'))
        || (t.starts_with('(') && t.ends_with(')'))
        || (t.starts_with('*') && t.ends_with('*'))
        || t.chars().all(|c| !c.is_alphanumeric());
    annotation || FILLERS.contains(&normalise(t).as_str())
}

/// Drops non-speech segments and merges consecutive repeats (whisper's loops), then renders the
/// result. No segments left means no speech: `srt` is `None`.
pub fn build(segments: Vec<Segment>, language: Option<String>) -> TranscribeResponse {
    let mut kept: Vec<Segment> = Vec::new();
    for s in segments {
        let text = s.text.split_whitespace().collect::<Vec<_>>().join(" ");
        if is_noise(&text) {
            continue;
        }
        if let Some(last) = kept.last_mut() {
            if normalise(&last.text) == normalise(&text) {
                last.end = last.end.max(s.end);
                continue;
            }
        }
        kept.push(Segment {
            start: s.start,
            end: s.end,
            text,
        });
    }
    if kept.is_empty() {
        return TranscribeResponse {
            music: false,
            srt: None,
            text: String::new(),
            language,
        };
    }
    let mut srt = String::new();
    for (i, s) in kept.iter().enumerate() {
        srt.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            i + 1,
            srt_time(s.start),
            srt_time(s.end.max(s.start)),
            s.text
        ));
    }
    TranscribeResponse {
        music: false,
        srt: Some(srt),
        text: kept
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join("\n"),
        language,
    }
}

/// `HH:MM:SS,mmm`.
fn srt_time(secs: f64) -> String {
    let ms = (secs.max(0.0) * 1000.0).round() as u64;
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

/// False too when the check itself fails: better some lyrics than a recording left out.
async fn is_music(wav: Bytes) -> bool {
    match tokio::task::spawn_blocking(move || crate::music::listen(&wav)).await {
        Ok(Ok(heard)) => heard.is_music(),
        Ok(Err(e)) => {
            tracing::warn!("can't check for music: {e:#}");
            false
        }
        Err(e) => {
            tracing::error!("the music check failed: {e}");
            false
        }
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct TranscribeQuery {
    /// Don't transcribe a recording that is music (see `music.rs`).
    #[serde(default)]
    skip_music: bool,
}

pub async fn transcribe_handler(
    State(state): State<AppState>,
    Query(query): Query<TranscribeQuery>,
    body: Bytes,
) -> Response {
    let Some(whisper) = &state.whisper else {
        return (
            StatusCode::NOT_IMPLEMENTED,
            "transcription isn't configured (PHOTOTAG_WHISPER_URL)",
        )
            .into_response();
    };
    if body.len() < 44 || &body[..4] != b"RIFF" {
        return (StatusCode::BAD_REQUEST, "expected a WAV file").into_response();
    }
    if query.skip_music && is_music(body.clone()).await {
        return Json(TranscribeResponse {
            music: true,
            ..Default::default()
        })
        .into_response();
    }
    match whisper.transcribe(body).await {
        Ok(t) => Json(t).into_response(),
        Err(e) => {
            tracing::warn!("transcription failed: {e:#}");
            (StatusCode::BAD_GATEWAY, format!("{e:#}")).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seg(start: f64, end: f64, text: &str) -> Segment {
        Segment {
            start,
            end,
            text: text.into(),
        }
    }

    #[test]
    fn stock_phrases_and_annotations_are_not_speech() {
        for t in [
            " Thank you.",
            "Thanks for watching!",
            "you",
            "[Music]",
            "(laughs)",
            "♪ ♪",
            "*applause*",
            "Subtitles by the Amara.org community",
            "",
        ] {
            assert!(is_noise(t), "{t:?}");
        }
        for t in ["Thank you, Grandma!", "Look at the ducks", "You did it"] {
            assert!(!is_noise(t), "{t:?}");
        }
    }

    #[test]
    fn only_filler_means_no_speech() {
        let r = build(
            vec![seg(0.8, 3.8, " Thank you."), seg(3.8, 7.1, " Thank you.")],
            Some("english".into()),
        );
        assert_eq!(r.srt, None);
        assert_eq!(r.text, "");
        assert_eq!(r.language.as_deref(), Some("english"));
    }

    #[test]
    fn speech_becomes_srt_with_repeats_merged_and_filler_dropped() {
        let r = build(
            vec![
                seg(0.0, 2.5, " Look at the ducks!"),
                seg(2.5, 4.0, " Thank you."),
                seg(4.0, 5.0, " Again,  again!"),
                seg(5.0, 6.0, " Again, again!"),
                seg(3725.5, 3727.25, " Bedtime."),
            ],
            None,
        );
        assert_eq!(
            r.srt.as_deref(),
            Some(
                "1\n00:00:00,000 --> 00:00:02,500\nLook at the ducks!\n\n\
                 2\n00:00:04,000 --> 00:00:06,000\nAgain, again!\n\n\
                 3\n01:02:05,500 --> 01:02:07,250\nBedtime.\n\n"
            )
        );
        assert_eq!(r.text, "Look at the ducks!\nAgain, again!\nBedtime.");
    }
}
