//! Video and audio through the real service: scan, transcribe, sidecar. Needs ffmpeg; each test
//! is skipped where it isn't installed.

mod helpers;

use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use helpers::spawn_mock_transcriber;
use phototag_watch::config::{RootConfig, WatchSettings};
use phototag_watch::exif::ExifTool;
use phototag_watch::index::{Index, Status};
use phototag_watch::service::{RuntimeSettings, Service, WorkResult};

const SRT: &str = "1\n00:00:00,500 --> 00:00:02,000\nHappy birthday Grandma\n\n";

fn have_ffmpeg() -> bool {
    let ok = std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok();
    if !ok {
        eprintln!("ffmpeg not installed: skipping");
    }
    ok
}

/// A `seconds`-long clip: video with a tone, or (`.m4a`/`.mp3`/`.wav`) sound only, or silent
/// video with `sound: false`.
fn clip(dir: &Path, name: &str, seconds: u32, sound: bool) -> PathBuf {
    let path = dir.join(name);
    let audio_only = matches!(
        path.extension().and_then(|e| e.to_str()),
        Some("m4a" | "mp3" | "wav")
    );
    let mut c = std::process::Command::new("ffmpeg");
    c.args(["-v", "error", "-y"]);
    if !audio_only {
        c.args([
            "-f",
            "lavfi",
            "-i",
            &format!("color=c=green:s=64x64:d={seconds}"),
        ]);
    }
    if sound {
        c.args([
            "-f",
            "lavfi",
            "-i",
            &format!("sine=frequency=300:duration={seconds}"),
        ]);
    }
    assert!(
        c.arg(&path).status().unwrap().success(),
        "ffmpeg made {name}"
    );
    path
}

fn service(root: &Path, server_url: String) -> Arc<Service> {
    Service::new(
        Arc::new(Index::open_in_memory().unwrap()),
        ExifTool::new(),
        RuntimeSettings {
            roots: vec![RootConfig {
                name: "media".into(),
                path: root.to_path_buf(),
            }],
            watch: WatchSettings::default(),
            scan_interval: Duration::from_secs(3600),
            max_attempts: 2,
            server_url,
            quiet_hours: Vec::new(),
            faces: Default::default(),
        },
        false,
    )
}

fn row(svc: &Service, path: &Path) -> phototag_watch::index::FileRow {
    let page = svc.index.search("", None, 0, 100).unwrap();
    let id = page
        .items
        .iter()
        .find(|r| Path::new(&r.path) == path)
        .unwrap_or_else(|| panic!("{} is indexed", path.display()))
        .id;
    svc.index.file(id).unwrap().unwrap()
}

#[tokio::test]
async fn video_and_audio_speech_goes_into_a_sidecar_and_the_search() {
    if !have_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let video = clip(dir.path(), "party.mp4", 4, true);
    let memo = clip(dir.path(), "memo.m4a", 4, true);
    let (url, requests) = spawn_mock_transcriber(Some(SRT)).await;
    let svc = service(dir.path(), url);

    assert_eq!(svc.scan_all().await.unwrap().new_or_changed, 2);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Tagged);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Tagged);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Idle);
    assert_eq!(requests.load(Ordering::SeqCst), 2);

    for f in [&video, &memo] {
        assert_eq!(
            std::fs::read_to_string(f.with_extension("srt")).unwrap(),
            SRT
        );
        let r = row(&svc, f);
        assert_eq!(r.status, Status::Tagged);
        assert_eq!(r.marker.as_deref(), Some("subtitles"));
        assert_eq!(r.description.as_deref(), Some("Happy birthday Grandma"));
    }
    let found = svc.index.search("grandma", None, 0, 10).unwrap();
    assert_eq!(found.items.len(), 2, "the words are searchable");

    // The sidecar is not something to scan, and a full rescan leaves both done.
    let again = svc.scan_all().await.unwrap();
    assert_eq!((again.seen, again.new_or_changed), (2, 0));
}

#[tokio::test]
async fn existing_subtitles_are_kept_and_no_speech_writes_nothing() {
    if !have_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let subtitled = clip(dir.path(), "film.mkv", 4, true);
    std::fs::write(
        subtitled.with_extension("srt"),
        "1\n00:00:01,000 --> 00:00:02,000\nTheir own words\n\n",
    )
    .unwrap();
    let quiet = clip(dir.path(), "wind.mov", 4, true);
    let (url, requests) = spawn_mock_transcriber(None).await;
    let svc = service(dir.path(), url);

    svc.scan_all().await.unwrap();
    // Already subtitled when scanned: done, never sent, words searchable.
    let r = row(&svc, &subtitled);
    assert_eq!(
        (r.status, r.marker.as_deref()),
        (Status::Tagged, Some("subtitles"))
    );
    assert_eq!(r.description.as_deref(), Some("Their own words"));

    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Tagged);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Idle);
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    let r = row(&svc, &quiet);
    assert_eq!(
        (r.status, r.marker.as_deref()),
        (Status::Tagged, Some("no-speech"))
    );
    assert!(
        !quiet.with_extension("srt").exists(),
        "no sidecar for no speech"
    );
    assert_eq!(
        std::fs::read_to_string(subtitled.with_extension("srt")).unwrap(),
        "1\n00:00:01,000 --> 00:00:02,000\nTheir own words\n\n"
    );
}

#[tokio::test]
async fn short_or_silent_clips_are_skipped_without_a_request() {
    if !have_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let short = clip(dir.path(), "MVIMG_1.mp4", 1, true);
    let silent = clip(dir.path(), "silent.mp4", 4, false);
    let (url, requests) = spawn_mock_transcriber(Some(SRT)).await;
    let svc = service(dir.path(), url);

    svc.scan_all().await.unwrap();
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Skipped);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Skipped);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Idle);
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert!(row(&svc, &short).last_error.unwrap().contains("too short"));
    assert!(row(&svc, &silent).last_error.unwrap().contains("no sound"));
}

#[tokio::test]
async fn emptying_the_media_list_leaves_media_alone() {
    if !have_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    clip(dir.path(), "party.mp4", 4, true);
    let (url, _) = spawn_mock_transcriber(Some(SRT)).await;
    let svc = service(dir.path(), url);
    let mut s = svc.settings();
    s.watch.media_extensions.clear();
    svc.set_settings(s);
    assert_eq!(svc.scan_all().await.unwrap().seen, 0);
}

#[tokio::test]
async fn music_is_left_out_unless_it_is_in_a_video() {
    if !have_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let song = clip(dir.path(), "song.mp3", 4, true);
    let recital = clip(dir.path(), "recital.mp4", 4, true);
    let (url, _) = spawn_mock_transcriber(Some(helpers::MUSIC)).await;
    let svc = service(dir.path(), url);

    svc.scan_all().await.unwrap();
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Tagged);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Tagged);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Idle);

    let r = row(&svc, &song);
    assert_eq!(
        (r.status, r.marker.as_deref()),
        (Status::Tagged, Some("music"))
    );
    assert!(!song.with_extension("srt").exists());
    assert_eq!(row(&svc, &recital).marker.as_deref(), Some("subtitles"));
    assert!(recital.with_extension("srt").exists());
}
