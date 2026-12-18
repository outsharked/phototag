mod helpers;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use helpers::{
    spawn_captioning_phototag_server, spawn_mock_phototag_server, spawn_mock_phototag_server_status,
};
use phototag_watch::config::{RootConfig, WatchSettings};
use phototag_watch::exif::{self, ExifTool};
use phototag_watch::index::{Index, Source, Status};
use phototag_watch::pipeline::rejected_keyword;
use phototag_watch::service::{RuntimeSettings, Service, WorkResult};

fn photo(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    image::RgbImage::new(4, 4)
        .save(&path)
        .expect("save test image");
    path
}

fn service(root: &Path, server_url: String, paused: bool) -> Arc<Service> {
    let settings = RuntimeSettings {
        roots: vec![RootConfig {
            name: "pictures".into(),
            path: root.to_path_buf(),
        }],
        watch: WatchSettings::default(),
        scan_interval: Duration::from_secs(3600),
        max_attempts: 2,
        server_url,
        quiet_hours: Vec::new(),
        faces: Default::default(),
    };
    Service::new(
        Arc::new(Index::open_in_memory().unwrap()),
        ExifTool::new(),
        settings,
        paused,
    )
}

#[tokio::test]
async fn scan_then_tag_writes_file_and_index() {
    let dir = tempfile::tempdir().unwrap();
    let a = photo(dir.path(), "a.jpg");
    photo(dir.path(), "b.png");
    std::fs::write(dir.path().join("notes.txt"), "not a photo").unwrap();
    exif::write_keywords(&a, &["Holiday".to_string()])
        .await
        .unwrap();

    let svc = service(
        dir.path(),
        spawn_mock_phototag_server(&["beach", "dog"]).await,
        false,
    );
    let summary = svc.scan_all().await.unwrap();
    assert_eq!((summary.seen, summary.new_or_changed), (2, 2));
    assert_eq!(svc.status().unwrap().counts.pending, 2);

    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Tagged);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Tagged);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Idle);

    let on_disk = exif::read_keywords(&a).await.unwrap();
    assert_eq!(&on_disk[..3], &["Holiday", "beach", "dog"]);
    assert!(on_disk[3].starts_with("phototag:v"));

    let page = svc.index.search("holiday", None, 0, 10).unwrap();
    let row = &page.items[0];
    assert_eq!(row.status, Status::Tagged);
    let sources: Vec<_> = row.keywords.iter().map(|k| k.source).collect();
    assert_eq!(sources, vec![Source::Existing, Source::Ai, Source::Ai]);
    assert_eq!(svc.status().unwrap().tagged_last_hour, 2);
    // Two tags a moment ago are too few to give a rate.
    assert_eq!(svc.status().unwrap().tagged_per_hour, None);

    // phototag's own writes don't count as changes on the next scan.
    let again = svc.scan_all().await.unwrap();
    assert_eq!((again.seen, again.new_or_changed), (2, 0));
}

#[tokio::test]
async fn failures_are_retried_then_left_failed() {
    let dir = tempfile::tempdir().unwrap();
    photo(dir.path(), "a.jpg");
    let svc = service(
        dir.path(),
        spawn_mock_phototag_server_status(502, "gateway down").await,
        false,
    );
    svc.scan_all().await.unwrap();

    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Failed);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Failed);
    // max_attempts = 2: nothing left to try.
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Idle);
    let failures = svc.index.failures(0, 10).unwrap();
    assert_eq!(failures.total, 1);
    assert!(failures.items[0]
        .last_error
        .as_deref()
        .unwrap()
        .contains("gateway down"));

    let id = failures.items[0].id;
    svc.index.retry(id).unwrap();
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Failed);
}

#[tokio::test]
async fn refused_images_are_skipped_not_retried() {
    let dir = tempfile::tempdir().unwrap();
    photo(dir.path(), "a.jpg");
    let svc = service(
        dir.path(),
        spawn_mock_phototag_server_status(422, "can't decode").await,
        false,
    );
    svc.scan_all().await.unwrap();
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Skipped);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Idle);
    assert_eq!(svc.status().unwrap().counts.skipped, 1);
}

#[tokio::test]
async fn retag_keeps_rejected_keywords_out() {
    let dir = tempfile::tempdir().unwrap();
    let a = photo(dir.path(), "a.jpg");
    exif::write_keywords(
        &a,
        &[
            "beach".to_string(),
            rejected_keyword("gravel"),
            "phototag:v0.0.1".to_string(),
        ],
    )
    .await
    .unwrap();
    let svc = service(
        dir.path(),
        spawn_mock_phototag_server(&["gravel", "shoreline"]).await,
        false,
    );
    svc.scan_all().await.unwrap();
    let id = svc.index.search("beach", None, 0, 1).unwrap().items[0].id;
    svc.index.request_retag(id).unwrap();
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Tagged);
    let on_disk = exif::read_keywords(&a).await.unwrap();
    assert!(on_disk.contains(&"shoreline".to_string()));
    assert!(!on_disk.contains(&"gravel".to_string()));
    assert!(on_disk.contains(&"phototag:rejected:gravel".to_string()));
}

#[tokio::test]
async fn missing_root_is_not_pruned_but_deleted_files_are() {
    let dir = tempfile::tempdir().unwrap();
    let a = photo(dir.path(), "a.jpg");
    photo(dir.path(), "b.jpg");
    let svc = service(
        dir.path(),
        spawn_mock_phototag_server(&["x", "y"]).await,
        false,
    );
    svc.scan_all().await.unwrap();
    assert_eq!(svc.status().unwrap().counts.total(), 2);

    std::fs::remove_file(&a).unwrap();
    assert_eq!(svc.scan_all().await.unwrap().removed, 1);
    assert_eq!(svc.status().unwrap().counts.total(), 1);

    // An unmounted share must not empty the index.
    let mut settings = svc.settings();
    settings.roots[0].path = dir.path().join("not-mounted");
    svc.set_settings(settings);
    assert_eq!(svc.scan_all().await.unwrap().removed, 0);
    assert_eq!(svc.status().unwrap().counts.total(), 1);
}

#[tokio::test]
async fn paused_worker_waits_until_resumed() {
    let dir = tempfile::tempdir().unwrap();
    photo(dir.path(), "a.jpg");
    let svc = service(
        dir.path(),
        spawn_mock_phototag_server(&["x", "y"]).await,
        true,
    );
    svc.scan_all().await.unwrap();
    tokio::spawn(svc.clone().run_worker());

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(svc.status().unwrap().counts.pending, 1);

    svc.resume();
    let mut tagged = false;
    for _ in 0..50 {
        if svc.status().unwrap().counts.tagged == 1 {
            tagged = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(tagged, "worker did not tag after resume");
}

#[tokio::test]
async fn nas_thumbnail_dirs_are_not_scanned() {
    let dir = tempfile::tempdir().unwrap();
    photo(dir.path(), "a.jpg");
    let thumbs = dir.path().join("@eaDir").join("a.jpg");
    std::fs::create_dir_all(&thumbs).unwrap();
    photo(&thumbs, "SYNOPHOTO_THUMB_XL.jpg");
    let svc = service(
        dir.path(),
        spawn_mock_phototag_server(&["x", "y"]).await,
        true,
    );
    let summary = svc.scan_all().await.unwrap();
    assert_eq!(summary.seen, 1);
}

#[test]
fn per_hour_measures_over_the_span_of_the_tags() {
    use phototag_watch::service::per_hour;
    // 18 tags over the 6 minutes since the first: 170 an hour, not 18.
    assert_eq!(per_hour(18, 1000, 1000 + 360), Some(170));
    // A full hour at 8 s each.
    assert_eq!(per_hour(451, 0, 3600), Some(450));
    assert_eq!(per_hour(2, 0, 600), None, "too few");
    assert_eq!(per_hour(10, 0, 30), None, "too short");
}

#[tokio::test]
async fn tagging_sends_folder_and_date_and_writes_the_caption_only_when_there_is_none() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("2014/Lisbon trip")).unwrap();
    let a = photo(&dir.path().join("2014/Lisbon trip"), "a.jpg");
    let b = photo(dir.path(), "b.jpg");
    let st = std::process::Command::new("exiftool")
        .args([
            "-q",
            "-overwrite_original",
            "-EXIF:DateTimeOriginal=2014:07:19 15:59:04",
        ])
        .arg(&a)
        .status()
        .unwrap();
    assert!(st.success());
    exif::write_tags(&b, &["mine".to_string()], Some("Grandma's own words."))
        .await
        .unwrap();

    let (url, seen) = spawn_captioning_phototag_server(
        &["tram", "street"],
        "A yellow tram on a Keller Street hill.",
    )
    .await;
    let svc = service(dir.path(), url, false);
    svc.scan_all().await.unwrap();
    while svc.work_one().await.unwrap() == WorkResult::Tagged {}

    let queries = seen.lock().unwrap().clone();
    assert!(
        queries.contains(&"folder=2014%2FLisbon+trip&taken=2014-07".to_string()),
        "{queries:?}"
    );
    assert!(
        queries.contains(&String::new()),
        "a file directly in the root sends no folder: {queries:?}"
    );

    // a had no description: it gets the caption. b keeps its own.
    let meta_a = exif::read_meta(&a).await.unwrap();
    assert_eq!(
        meta_a.description.as_deref(),
        Some("A yellow tram on a Keller Street hill.")
    );
    let meta_b = exif::read_meta(&b).await.unwrap();
    assert_eq!(meta_b.description.as_deref(), Some("Grandma's own words."));

    // Descriptions are searchable: a word only in the caption finds a, one only in b's finds b.
    let hits = svc.index.search("keller", None, 0, 10).unwrap();
    assert_eq!(hits.items.len(), 1);
    assert_eq!(
        hits.items[0].description.as_deref(),
        Some("A yellow tram on a Keller Street hill.")
    );
    assert_eq!(
        svc.index
            .search("grandma's", None, 0, 10)
            .unwrap()
            .items
            .len(),
        1
    );
}

#[tokio::test]
async fn a_scan_indexes_descriptions_already_in_the_photos() {
    let dir = tempfile::tempdir().unwrap();
    let a = photo(dir.path(), "a.jpg");
    exif::write_tags(&a, &["x".to_string()], Some("Picnic at Walden Pond."))
        .await
        .unwrap();
    let svc = service(dir.path(), spawn_mock_phototag_server(&["dog"]).await, true);
    svc.scan_all().await.unwrap();
    assert_eq!(
        svc.index.search("walden", None, 0, 10).unwrap().items.len(),
        1
    );
}

#[tokio::test]
async fn a_pause_survives_a_restart_until_resumed() {
    let dir = tempfile::tempdir().unwrap();
    let url = spawn_mock_phototag_server(&["dog"]).await;
    let index = Arc::new(Index::open_in_memory().unwrap());
    let settings = |url: String| RuntimeSettings {
        roots: vec![RootConfig {
            name: "pictures".into(),
            path: dir.path().to_path_buf(),
        }],
        watch: WatchSettings::default(),
        scan_interval: Duration::from_secs(3600),
        max_attempts: 2,
        server_url: url,
        quiet_hours: Vec::new(),
        faces: Default::default(),
    };
    let first = Service::new(index.clone(), ExifTool::new(), settings(url.clone()), false);
    first.pause();
    drop(first);

    let second = Service::new(index.clone(), ExifTool::new(), settings(url.clone()), false);
    assert!(
        second.status().unwrap().paused,
        "still paused after a restart"
    );
    second.resume();
    drop(second);

    let third = Service::new(index, ExifTool::new(), settings(url), false);
    assert!(!third.status().unwrap().paused, "resume is remembered too");
}

#[tokio::test]
async fn quiet_hours_start_no_tagging_until_they_are_removed() {
    let dir = tempfile::tempdir().unwrap();
    photo(dir.path(), "a.jpg");
    let svc = service(
        dir.path(),
        spawn_mock_phototag_server(&["dog"]).await,
        false,
    );
    svc.scan_all().await.unwrap();

    let mut s = svc.settings();
    s.quiet_hours = vec!["daily 00:00-24:00".parse().unwrap()];
    svc.save_settings(s.clone()).unwrap();
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Quiet);
    assert_eq!(
        svc.status().unwrap().counts.pending,
        1,
        "nothing was tagged"
    );
    assert!(svc
        .status()
        .unwrap()
        .quiet_until
        .unwrap()
        .starts_with("never"));

    s.quiet_hours.clear();
    svc.save_settings(s).unwrap();
    assert_eq!(svc.status().unwrap().quiet_until, None);
    assert_eq!(svc.work_one().await.unwrap(), WorkResult::Tagged);
}

#[tokio::test]
async fn ignore_patterns_keep_files_out_of_the_index_and_unwritten() {
    let dir = tempfile::tempdir().unwrap();
    for d in [
        "pictures/code",
        "code/app",
        "to-file/_incoming/x",
        "to-file/ebay",
    ] {
        std::fs::create_dir_all(dir.path().join(d)).unwrap();
    }
    let kept = photo(dir.path(), "pictures/code/a.jpg");
    let late = photo(dir.path(), "to-file/ebay/b.jpg");
    let logo = photo(dir.path(), "code/app/logo.png");
    photo(dir.path(), "to-file/_incoming/x/c.jpg");
    let logo_before = std::fs::read(&logo).unwrap();
    let late_before = std::fs::read(&late).unwrap();

    let svc = service(
        dir.path(),
        spawn_mock_phototag_server(&["dog"]).await,
        false,
    );
    let mut s = svc.settings();
    s.watch.ignore = vec!["/code/".into(), "/to-file/_incoming/".into()];
    svc.save_settings(s.clone()).unwrap();
    assert_eq!(svc.scan_all().await.unwrap().seen, 2);

    // A folder inside an ignored one, scanned by itself (as the change feed does), stays out.
    svc.scan_subtree("pictures", "code/app").await.unwrap();
    svc.scan_subtree("pictures", "to-file").await.unwrap();
    svc.scan_file("pictures", "code/app/logo.png")
        .await
        .unwrap();
    assert_eq!(svc.status().unwrap().counts.pending, 2);

    // Ignored after it was queued: the worker doesn't wait for the scan to drop it.
    s.watch.ignore.push("/to-file/".into());
    svc.save_settings(s).unwrap();
    while svc.work_one().await.unwrap() != WorkResult::Idle {}
    assert!(exif::read_keywords(&kept)
        .await
        .unwrap()
        .contains(&"dog".to_string()));
    assert_eq!(std::fs::read(&logo).unwrap(), logo_before);
    assert_eq!(std::fs::read(&late).unwrap(), late_before);
    let c = svc.status().unwrap().counts;
    assert_eq!((c.pending, c.tagged), (0, 1));
}

#[tokio::test]
async fn run_now_overrides_quiet_hours_until_they_end_restarts_included() {
    let dir = tempfile::tempdir().unwrap();
    photo(dir.path(), "a.jpg");
    let url = spawn_mock_phototag_server(&["dog"]).await;
    let index = Arc::new(Index::open_in_memory().unwrap());
    let settings = |url: String| RuntimeSettings {
        roots: vec![RootConfig {
            name: "pictures".into(),
            path: dir.path().to_path_buf(),
        }],
        watch: WatchSettings::default(),
        scan_interval: Duration::from_secs(3600),
        max_attempts: 2,
        server_url: url,
        quiet_hours: vec!["daily 00:00-24:00".parse().unwrap()],
        faces: Default::default(),
    };
    let now = jiff::Zoned::now().datetime();

    let first = Service::new(index.clone(), ExifTool::new(), settings(url.clone()), false);
    first.scan_all().await.unwrap();
    assert_eq!(first.work_one().await.unwrap(), WorkResult::Quiet);
    first.override_quiet(now);
    let st = first.status().unwrap();
    assert_eq!(st.quiet_until, None, "not quiet while overridden");
    assert!(st.quiet_override_until.is_some());
    drop(first);

    let second = Service::new(index.clone(), ExifTool::new(), settings(url.clone()), false);
    assert!(
        second.status().unwrap().quiet_override_until.is_some(),
        "the override survives a restart"
    );
    assert_eq!(second.work_one().await.unwrap(), WorkResult::Tagged);

    second.end_quiet_override();
    assert!(
        second.status().unwrap().quiet_until.is_some(),
        "quiet again"
    );
    drop(second);
    let third = Service::new(index, ExifTool::new(), settings(url), false);
    assert_eq!(
        third.status().unwrap().quiet_override_until,
        None,
        "ending it is remembered too"
    );
}

#[tokio::test]
async fn run_now_lasts_only_until_the_quiet_hours_end() {
    let dir = tempfile::tempdir().unwrap();
    let svc = service(
        dir.path(),
        spawn_mock_phototag_server(&["dog"]).await,
        false,
    );
    let mut s = svc.settings();
    s.quiet_hours = vec!["daily 22:00-07:00".parse().unwrap()];
    svc.save_settings(s).unwrap();
    let night = jiff::civil::date(2026, 12, 18).at(23, 0, 0, 0);
    let morning = jiff::civil::date(2026, 12, 19).at(7, 0, 0, 0);

    svc.override_quiet(night);
    assert_eq!(svc.quiet_state(night), None);
    assert_eq!(svc.quiet_override_at(night).as_deref(), Some("Sat 07:00"));
    assert_eq!(
        svc.quiet_override_at(morning),
        None,
        "over when quiet hours end"
    );
    let next_night = jiff::civil::date(2026, 12, 19).at(23, 0, 0, 0);
    assert!(
        svc.quiet_state(next_night).is_some(),
        "the next quiet hours apply as usual"
    );

    let noon = jiff::civil::date(2026, 12, 19).at(12, 0, 0, 0);
    svc.override_quiet(noon);
    assert_eq!(
        svc.quiet_override_at(noon),
        None,
        "nothing to override outside quiet hours"
    );
}
