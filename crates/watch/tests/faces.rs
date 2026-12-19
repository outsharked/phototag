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
use phototag_watch::index::Source;
use phototag_watch::regions::FilePeople;
use phototag_watch::service::{FaceWork, NameWork, RuntimeSettings, Service};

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

/// [`PHOTO`] stored turned left, with EXIF saying to turn it right to view it (orientation 6).
fn sideways() -> Vec<u8> {
    let turned = image::load_from_memory(PHOTO).unwrap().rotate270();
    let mut jpeg = std::io::Cursor::new(Vec::new());
    turned
        .write_to(&mut jpeg, image::ImageFormat::Jpeg)
        .unwrap();
    let mut exif = b"\xff\xe1\x00\x22Exif\0\0MM\0\x2a\0\0\0\x08\0\x01".to_vec();
    exif.extend_from_slice(b"\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0");
    let mut body = jpeg.into_inner();
    body.splice(2..2, exif);
    body
}

/// Scans, then finds faces and writes names until there's nothing left to do.
async fn settle(svc: &Arc<Service>) {
    svc.scan_all().await.unwrap();
    for _ in 0..50 {
        match svc.write_names_to_one().await.unwrap() {
            NameWork::Idle | NameWork::Busy => {}
            NameWork::Failed => panic!("writing names failed"),
            _ => continue,
        }
        if svc.find_faces_in_one().await.unwrap() == FaceWork::Idle {
            return;
        }
    }
    panic!("never settles");
}

fn faces_of(svc: &Service, name: &str) -> Vec<phototag_watch::faces::FaceRow> {
    let files = svc.index.search("", None, 0, 100).unwrap().items;
    let file = files.iter().find(|f| f.path.ends_with(name)).unwrap();
    svc.index.faces_in(file.id).unwrap()
}

fn names_of(svc: &Service, name: &str) -> Vec<Option<String>> {
    let faces = faces_of(svc, name);
    faces.into_iter().map(|f| f.person).collect()
}

fn some(names: [&str; 3]) -> Vec<Option<String>> {
    names.map(|n| Some(n.to_string())).to_vec()
}

async fn people(path: &Path) -> FilePeople {
    phototag_watch::exif::shared()
        .read_people(path)
        .await
        .unwrap()
}

/// Runs exiftool as another program would.
fn exiftool(args: &[&str], path: &Path) -> String {
    let out = std::process::Command::new("exiftool")
        .args(args)
        .arg(path)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

/// A library of two photos of the same people, one of them stored sideways, with the people
/// named in that one.
async fn named_library(dir: &Path) -> (Arc<Service>, String) {
    std::fs::write(dir.join("a.jpg"), sideways()).unwrap();
    let mirrored = image::load_from_memory(PHOTO).unwrap().fliph();
    mirrored.save(dir.join("b.png")).unwrap();
    phototag_watch::exif::write_keywords(&dir.join("a.jpg"), &["moon".to_string()])
        .await
        .unwrap();
    let server = spawn_phototag_server("http://127.0.0.1:9".into()).await;
    let svc = service(dir, server.clone());
    settle(&svc).await;
    for (face, name) in faces_of(&svc, "a.jpg")
        .iter()
        .zip(["Anna", "Ben", "Carl Smith"])
    {
        svc.index.name_faces(&[face.id], name).unwrap();
    }
    svc.index.rematch_faces(&FaceSettings::default()).unwrap();
    (svc, server)
}

#[tokio::test]
async fn names_go_into_the_photos_where_other_programs_look() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, _) = named_library(dir.path()).await;
    let (a, b) = (dir.path().join("a.jpg"), dir.path().join("b.png"));
    let pixels = image::open(&a).unwrap();
    let before = std::fs::metadata(&a).unwrap().modified().unwrap();
    settle(&svc).await;

    assert_eq!(image::open(&a).unwrap(), pixels, "the picture is untouched");
    assert_eq!(std::fs::metadata(&a).unwrap().modified().unwrap(), before);
    let left = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(left, 2, "no backups or temporary files");

    let json = exiftool(
        &[
            "-j",
            "-n",
            "-struct",
            "-RegionInfo",
            "-Subject",
            "-Keywords",
            "-TagsList",
            "-HierarchicalSubject",
        ],
        &a,
    );
    let json: serde_json::Value = serde_json::from_str(&json).unwrap();
    let names = ["Anna", "Ben", "Carl Smith"];
    let list = |key: &str| -> Vec<String> {
        let v = json[0][key].as_array().unwrap().iter();
        v.map(|v| v.as_str().unwrap().to_string()).collect()
    };
    assert_eq!(list("Keywords"), ["moon", "Anna", "Ben", "Carl Smith"]);
    assert_eq!(list("Subject"), list("Keywords"));
    assert_eq!(list("TagsList"), names.map(|n| format!("People/{n}")));
    assert_eq!(
        list("HierarchicalSubject"),
        names.map(|n| format!("People|{n}"))
    );
    let info = &json[0]["RegionInfo"];
    assert_eq!(
        (
            info["AppliedToDimensions"]["W"].as_u64(),
            info["AppliedToDimensions"]["H"].as_u64()
        ),
        (Some(629), Some(800)),
        "the size as stored"
    );
    // How Immich places a region in a photo of orientation 6.
    let faces = faces_of(&svc, "a.jpg");
    for (region, (face, name)) in info["RegionList"]
        .as_array()
        .unwrap()
        .iter()
        .zip(faces.iter().zip(names))
    {
        assert_eq!(
            (&region["Name"], &region["Type"]),
            (&name.into(), &"Face".into())
        );
        let area = |k: &str| region["Area"][k].as_f64().unwrap() as f32;
        let (x, y) = (1.0 - area("Y"), area("X"));
        assert!((x - (face.x + face.w / 2.0)).abs() < 1e-3, "{name}");
        assert!((y - (face.y + face.h / 2.0)).abs() < 1e-3, "{name}");
        assert!((area("W") - face.h).abs() < 1e-3 && (area("H") - face.w).abs() < 1e-3);
    }

    // The other photo's matches are in its file too, marked as nobody's word.
    let found = people(&b).await.named();
    assert_eq!(found.len(), 3);
    assert!(found.iter().all(|n| n.auto));

    // Searchable, and phototag's own writes are no change.
    assert_eq!(
        svc.index.search("carl smith", None, 0, 10).unwrap().total,
        2
    );
    let file = &svc.index.search("moon", None, 0, 10).unwrap().items[0];
    let sources: Vec<_> = file.keywords.iter().map(|k| k.source).collect();
    assert_eq!(sources[1..], [Source::Face; 3]);
    assert_eq!(svc.scan_all().await.unwrap().new_or_changed, 0);
}

#[tokio::test]
async fn a_new_index_gets_the_names_back_from_the_files() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, server) = named_library(dir.path()).await;
    settle(&svc).await;
    let files = ["a.jpg", "b.png"].map(|f| std::fs::read(dir.path().join(f)).unwrap());

    let fresh = service(dir.path(), server);
    settle(&fresh).await;
    assert_eq!(
        names_of(&fresh, "a.jpg"),
        some(["Anna", "Ben", "Carl Smith"])
    );
    assert_eq!(
        names_of(&fresh, "b.png"),
        some(["Carl Smith", "Ben", "Anna"])
    );
    let source = |f| faces_of(&fresh, f)[0].source;
    assert_eq!(source("a.jpg"), Some(FaceSource::File));
    assert_eq!(source("b.png"), Some(FaceSource::Auto));
    let after = ["a.jpg", "b.png"].map(|f| std::fs::read(dir.path().join(f)).unwrap());
    assert!(files == after, "nothing to write");
}

#[tokio::test]
async fn a_rejected_match_leaves_the_file_for_good() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, server) = named_library(dir.path()).await;
    settle(&svc).await;
    let b = dir.path().join("b.png");
    let carl = faces_of(&svc, "b.png")[0].id;
    svc.index.reject_faces(&[carl]).unwrap();
    svc.index.rematch_faces(&FaceSettings::default()).unwrap();
    settle(&svc).await;
    let p = people(&b).await;
    assert_eq!(p.named().len(), 2);
    let mut keywords = p.keywords.clone();
    keywords.sort();
    assert_eq!(
        keywords,
        ["Anna", "Ben", "phototag:rejected:people/carl smith"]
    );
    assert!(!exiftool(&["-TagsList"], &b).contains("Carl"));

    let fresh = service(dir.path(), server);
    settle(&fresh).await;
    let names = names_of(&fresh, "b.png");
    assert_eq!(names, [None, Some("Ben".into()), Some("Anna".into())]);
}

#[tokio::test]
async fn names_changed_by_another_program_are_followed() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, _) = named_library(dir.path()).await;
    settle(&svc).await;
    let b = dir.path().join("b.png");
    // It renames one person, and takes out another.
    let mut p = people(&b).await;
    let list = p.info["RegionList"].as_array_mut().unwrap();
    let at = |list: &Vec<serde_json::Value>, n: &str| list.iter().position(|r| r["Name"] == n);
    let ben = at(list, "Ben").unwrap();
    list[ben]["Name"] = "Dora".into();
    list[ben].as_object_mut().unwrap().remove("Description");
    let anna = at(list, "Anna").unwrap();
    list.remove(anna);
    let edit = phototag_watch::regions::PeopleEdit {
        info: p.info,
        add_keywords: vec!["phototag:v0.5.1".into()],
        ..Default::default()
    };
    phototag_watch::exif::shared()
        .write_people(&b, &edit, "People")
        .await
        .unwrap();
    settle(&svc).await;
    let names = names_of(&svc, "b.png");
    assert_eq!(
        names,
        [Some("Carl Smith".into()), Some("Dora".into()), None]
    );
    assert_eq!(faces_of(&svc, "b.png")[1].source, Some(FaceSource::File));
    assert_eq!(people(&b).await.named().len(), 2, "Anna isn't put back");
}

#[tokio::test]
async fn a_photo_changed_since_it_was_read_is_read_again_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let (svc, _) = named_library(dir.path()).await;
    let a = dir.path().join("a.jpg");
    phototag_watch::exif::write_keywords(&a, &["moon".to_string(), "new".to_string()])
        .await
        .unwrap();
    assert_eq!(svc.write_names_to_one().await.unwrap(), NameWork::Changed);
    assert_eq!(people(&a).await.keywords, ["moon", "new"]);
    settle(&svc).await;
    assert_eq!(
        people(&a).await.keywords,
        ["moon", "new", "Anna", "Ben", "Carl Smith"]
    );
}
