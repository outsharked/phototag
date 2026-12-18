//! The face pass against a real `phototag-server`, models included.

mod helpers;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use helpers::{spawn_mock_phototag_server, spawn_phototag_server};
use phototag_watch::config::{RootConfig, WatchSettings};
use phototag_watch::exif::ExifTool;
use phototag_watch::faces::{FaceSettings, FaceSource};
use phototag_watch::index::Index;
use phototag_watch::service::{FaceWork, RuntimeSettings, Service};

/// A public-domain photo of three people.
const PHOTO: &[u8] = include_bytes!("../../server/tests/data/three-faces.jpg");

fn service(root: &Path, server_url: String) -> Arc<Service> {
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
        faces: FaceSettings {
            enabled: true,
            ..Default::default()
        },
    };
    let index = Arc::new(Index::open_in_memory().unwrap());
    Service::new(index, ExifTool::new(), settings, false)
}

#[tokio::test]
async fn people_named_once_are_recognised_in_the_next_photo() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.jpg"), PHOTO).unwrap();
    std::fs::write(dir.path().join("clip.mp4"), "a video").unwrap();
    std::fs::write(dir.path().join("broken.jpg"), "not a photo").unwrap();
    let server = spawn_phototag_server("http://127.0.0.1:9".into()).await;
    let svc = service(dir.path(), server);
    svc.scan_all().await.unwrap();
    let mut found = Vec::new();
    loop {
        match svc.find_faces_in_one().await.unwrap() {
            FaceWork::Idle => break,
            w => found.push(w),
        }
    }
    found.sort_by_key(|w| format!("{w:?}"));
    assert_eq!(
        found,
        [FaceWork::Found(3), FaceWork::Skipped, FaceWork::Skipped]
    );
    let counts = svc.index.face_counts().unwrap();
    assert_eq!((counts.scanned, counts.photos, counts.faces), (1, 1, 3));
    // Looking for faces never writes to the photo.
    assert_eq!(std::fs::read(dir.path().join("a.jpg")).unwrap(), PHOTO);

    let file = svc.index.search("", None, 0, 10).unwrap().items;
    let a = file.iter().find(|f| f.path.ends_with("a.jpg")).unwrap().id;
    let faces = svc.index.faces_in(a).unwrap();
    for (face, name) in faces.iter().zip(["Left", "Middle", "Right"]) {
        svc.index.name_faces(&[face.id], name).unwrap();
    }

    // The same people, mirrored: they're found the other way round.
    let mirrored = image::load_from_memory(PHOTO).unwrap().fliph();
    mirrored.save(dir.path().join("b.png")).unwrap();
    svc.scan_all().await.unwrap();
    assert_eq!(svc.find_faces_in_one().await.unwrap(), FaceWork::Found(3));
    let file = svc.index.search("", None, 0, 10).unwrap().items;
    let b = file.iter().find(|f| f.path.ends_with("b.png")).unwrap().id;
    let faces = svc.index.faces_in(b).unwrap();
    let names: Vec<_> = faces.iter().map(|f| f.person.as_deref()).collect();
    assert_eq!(names, [Some("Right"), Some("Middle"), Some("Left")]);
    assert!(faces.iter().all(|f| f.source == Some(FaceSource::Auto)));
}

#[tokio::test]
async fn a_server_that_is_away_or_too_old_costs_no_attempts() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.jpg"), PHOTO).unwrap();
    let too_old = spawn_mock_phototag_server(&["dog"]).await;
    for url in ["http://127.0.0.1:9".to_string(), too_old] {
        let svc = service(dir.path(), url);
        svc.scan_all().await.unwrap();
        for _ in 0..4 {
            assert!(svc.find_faces_in_one().await.is_err());
        }
        assert!(svc.index.next_face_job(1).unwrap().is_some());
    }
}
