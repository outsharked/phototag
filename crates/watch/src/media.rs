//! Video and audio: the speech, transcribed by phototag-server, goes in a SubRip sidecar next to
//! the file (`clip.mp4` → `clip.srt`, `memo.m4a` → `memo.srt`), where players pick it up and
//! search indexers read it.
//!
//! ffprobe and ffmpeg (on `PATH`) do the reading: ffprobe for the length and whether there is
//! any sound, ffmpeg to turn the sound into the 16 kHz mono WAV whisper wants. The recording
//! itself is never written to. A sidecar that already exists is never replaced; one is never
//! written for a recording with no speech (the index remembers that instead).

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

/// Shorter clips are skipped: phone "motion photos" (a second or two around a still) and
/// accidental taps, almost never speech.
pub const MIN_SECONDS: f64 = 3.0;

/// The most audio sent: phototag-server accepts two hours.
pub const MAX_SECONDS: f64 = 2.0 * 3600.0;

/// What ffprobe says about a recording.
#[derive(Debug, Clone, PartialEq)]
pub struct Probe {
    pub seconds: f64,
    pub has_audio: bool,
    /// Moving pictures: an audio file's cover art doesn't count.
    pub has_video: bool,
}

#[derive(Deserialize)]
struct ProbeJson {
    #[serde(default)]
    streams: Vec<ProbeStream>,
    #[serde(default)]
    format: Option<ProbeFormat>,
}

#[derive(Deserialize)]
struct ProbeStream {
    #[serde(default)]
    codec_type: Option<String>,
    #[serde(default)]
    disposition: Disposition,
    #[serde(default)]
    duration: Option<String>,
}

#[derive(Default, Deserialize)]
struct Disposition {
    #[serde(default)]
    attached_pic: u8,
}

#[derive(Deserialize)]
struct ProbeFormat {
    #[serde(default)]
    duration: Option<String>,
}

pub async fn probe(path: &Path) -> Result<Probe> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-print_format", "json", "-show_entries"])
        .arg("format=duration:stream=codec_type,duration:stream_disposition=attached_pic")
        .arg(path)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("running ffprobe (is ffmpeg installed?)")?;
    if !out.status.success() {
        bail!(
            "ffprobe can't read {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    parse_probe(&out.stdout)
}

fn parse_probe(json: &[u8]) -> Result<Probe> {
    let p: ProbeJson = serde_json::from_slice(json).context("parsing ffprobe's output")?;
    let num = |s: &Option<String>| s.as_deref().and_then(|d| d.parse::<f64>().ok());
    let seconds = p
        .format
        .as_ref()
        .and_then(|f| num(&f.duration))
        .or_else(|| {
            p.streams
                .iter()
                .filter_map(|s| num(&s.duration))
                .reduce(f64::max)
        })
        .unwrap_or(0.0);
    let has_audio = p
        .streams
        .iter()
        .any(|s| s.codec_type.as_deref() == Some("audio"));
    let has_video = p
        .streams
        .iter()
        .any(|s| s.codec_type.as_deref() == Some("video") && s.disposition.attached_pic == 0);
    Ok(Probe {
        seconds,
        has_audio,
        has_video,
    })
}

/// The (first) sound track as 16 kHz mono 16-bit WAV, at most [`MAX_SECONDS`] long. Written to a file in
/// `tmp_dir` rather than a pipe so the WAV header carries real sizes.
pub async fn extract_wav(path: &Path, tmp_dir: &Path) -> Result<Vec<u8>> {
    tokio::fs::create_dir_all(tmp_dir)
        .await
        .with_context(|| format!("creating {}", tmp_dir.display()))?;
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = tmp_dir.join(format!("audio-{}-{n}.wav", std::process::id()));
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y", "-i"])
        .arg(path)
        .args([
            "-vn",
            "-map",
            "0:a:0",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-c:a",
            "pcm_s16le",
        ])
        .args(["-t", &MAX_SECONDS.to_string()])
        .arg(&tmp)
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output()
        .await
        .context("running ffmpeg (is it installed?)")?;
    let result = if out.status.success() {
        tokio::fs::read(&tmp)
            .await
            .with_context(|| format!("reading {}", tmp.display()))
    } else {
        Err(anyhow::anyhow!(
            "ffmpeg can't extract the sound of {}: {}",
            path.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    };
    let _ = tokio::fs::remove_file(&tmp).await;
    result
}

/// `dir/clip.mp4` → `dir/clip.srt`.
pub fn sidecar_path(video: &Path) -> PathBuf {
    video.with_extension("srt")
}

/// Writes the sidecar unless one already exists (then `Ok(false)`). Written to a temporary name
/// and linked into place, so a crash never leaves half a file and a sidecar that appears in the
/// meantime is kept.
pub async fn write_sidecar(video: &Path, srt: &str) -> Result<bool> {
    let target = sidecar_path(video);
    if tokio::fs::try_exists(&target).await.unwrap_or(false) {
        return Ok(false);
    }
    let tmp = target.with_extension("srt.phototag-tmp");
    {
        let mut f = tokio::fs::File::create(&tmp)
            .await
            .with_context(|| format!("creating {}", tmp.display()))?;
        f.write_all(srt.as_bytes()).await?;
        f.sync_all().await?;
    }
    let linked = tokio::fs::hard_link(&tmp, &target).await;
    let _ = tokio::fs::remove_file(&tmp).await;
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        // Some network shares can't hard-link: fall back to an exclusive create.
        Err(_) => {
            let mut f = match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&target)
                .await
            {
                Ok(f) => f,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Ok(false),
                Err(e) => return Err(e).with_context(|| format!("creating {}", target.display())),
            };
            f.write_all(srt.as_bytes()).await?;
            f.sync_all().await?;
            Ok(true)
        }
    }
}

/// The words of an existing sidecar (SubRip or WebVTT), one cue per line: what the index
/// searches. `None` if there is no sidecar.
pub fn read_sidecar_text(video: &Path) -> Option<String> {
    let mut found = None;
    for ext in ["srt", "vtt"] {
        if let Ok(bytes) = std::fs::read(video.with_extension(ext)) {
            found = Some(subtitle_text(&String::from_utf8_lossy(&bytes)));
            break;
        }
    }
    found
}

/// Cue text only: no numbers, timings, headers or formatting tags.
pub fn subtitle_text(subs: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    for line in subs.trim_start_matches('\u{feff}').lines() {
        let l = line.trim();
        if l.is_empty()
            || l == "WEBVTT"
            || l.contains("-->")
            || l.chars().all(|c| c.is_ascii_digit())
        {
            continue;
        }
        let mut text = String::new();
        let mut in_tag = false;
        for c in l.chars() {
            match c {
                '<' => in_tag = true,
                '>' if in_tag => in_tag = false,
                _ if !in_tag => text.push(c),
                _ => {}
            }
        }
        let text = text.trim().to_string();
        if !text.is_empty() && lines.last() != Some(&text) {
            lines.push(text);
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probe_output_gives_length_and_sound() {
        let p = parse_probe(
            br#"{"streams":[{"codec_type":"video","duration":"9.36"},{"codec_type":"audio"}],
                 "format":{"duration":"9.357489"}}"#,
        )
        .unwrap();
        assert_eq!(
            p,
            Probe {
                seconds: 9.357489,
                has_audio: true,
                has_video: true
            }
        );
        let p = parse_probe(br#"{"streams":[{"codec_type":"video","duration":"1.13"}]}"#).unwrap();
        assert_eq!(
            p,
            Probe {
                seconds: 1.13,
                has_audio: false,
                has_video: true
            }
        );
        // A song with cover art.
        let p = parse_probe(
            br#"{"streams":[{"codec_type":"audio","disposition":{"attached_pic":0}},
                 {"codec_type":"video","disposition":{"attached_pic":1}}]}"#,
        )
        .unwrap();
        assert!(p.has_audio && !p.has_video);
    }

    #[test]
    fn subtitle_text_keeps_only_the_words() {
        let srt = "\u{feff}1\n00:00:00,000 --> 00:00:02,500\nLook at <i>the</i> ducks!\n\n\
                   2\n00:00:04,000 --> 00:00:06,000\nLook at the ducks!\n\n3\n00:00:07,000 --> 00:00:08,000\n2024\n";
        assert_eq!(subtitle_text(srt), "Look at the ducks!");
        let vtt = "WEBVTT\n\n00:01.000 --> 00:02.000\nHello there\n";
        assert_eq!(subtitle_text(vtt), "Hello there");
    }

    #[tokio::test]
    async fn a_sidecar_is_written_once_and_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let video = dir.path().join("clip.MP4");
        std::fs::write(&video, b"not really a video").unwrap();
        assert_eq!(sidecar_path(&video), dir.path().join("clip.srt"));
        assert!(read_sidecar_text(&video).is_none());

        assert!(
            write_sidecar(&video, "1\n00:00:00,000 --> 00:00:01,000\nFirst\n\n")
                .await
                .unwrap()
        );
        assert!(
            !write_sidecar(&video, "1\n00:00:00,000 --> 00:00:01,000\nSecond\n\n")
                .await
                .unwrap()
        );
        assert_eq!(read_sidecar_text(&video).as_deref(), Some("First"));
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names.len(), 2, "no temporary file left: {names:?}");
    }

    /// Needs ffmpeg; skipped where it isn't installed.
    #[tokio::test]
    async fn real_video_is_probed_and_its_sound_extracted() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            eprintln!("ffmpeg not installed: skipping");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let with = dir.path().join("with.mp4");
        let without = dir.path().join("without.mp4");
        let make = |out: &Path, audio: bool| {
            let mut c = std::process::Command::new("ffmpeg");
            c.args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "color=c=blue:s=64x64:d=4",
            ]);
            if audio {
                c.args([
                    "-f",
                    "lavfi",
                    "-i",
                    "sine=frequency=440:duration=4",
                    "-shortest",
                ]);
            }
            assert!(c.arg(out).status().unwrap().success());
        };
        make(&with, true);
        make(&without, false);

        let p = probe(&with).await.unwrap();
        assert!(p.has_audio && (3.5..4.5).contains(&p.seconds), "{p:?}");
        assert!(!probe(&without).await.unwrap().has_audio);

        let wav = extract_wav(&with, &dir.path().join("tmp")).await.unwrap();
        assert_eq!(&wav[..4], b"RIFF");
        // About 4 s at 32,000 bytes a second.
        assert!((110_000..150_000).contains(&wav.len()), "{}", wav.len());
        assert!(probe(&dir.path().join("missing.mp4")).await.is_err());
    }
}
