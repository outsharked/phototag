mod helpers;

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::{extract::State, http::HeaderMap, routing::get, Router};
use helpers::spawn_mock_phototag_server;
use phototag_watch::config::{FeedConfig, RootConfig, WatchSettings};
use phototag_watch::exif::ExifTool;
use phototag_watch::feed::Feed;
use phototag_watch::index::Index;
use phototag_watch::service::{RuntimeSettings, Service};

#[derive(Clone, Default)]
struct Fake {
    replies: Arc<Mutex<VecDeque<(u16, String)>>>,
    requests: Arc<Mutex<Vec<(String, String)>>>, // (query, authorization)
}

async fn changes(
    State(f): State<Fake>,
    headers: HeaderMap,
    uri: axum::http::Uri,
) -> (axum::http::StatusCode, String) {
    f.requests.lock().unwrap().push((
        uri.query().unwrap_or("").to_string(),
        headers
            .get("authorization")
            .map(|v| v.to_str().unwrap().to_string())
            .unwrap_or_default(),
    ));
    let (code, body) = f
        .replies
        .lock()
        .unwrap()
        .pop_front()
        .unwrap_or((200, r#"{"cursor":"idle","more":false,"changes":[]}"#.into()));
    (axum::http::StatusCode::from_u16(code).unwrap(), body)
}

impl Fake {
    async fn start(&self) -> String {
        let app = Router::new()
            .route("/changes", get(changes))
            .with_state(self.clone());
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        url
    }

    fn reply(&self, code: u16, body: &str) {
        self.replies
            .lock()
            .unwrap()
            .push_back((code, body.to_string()));
    }

    fn queries(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|r| r.0.clone())
            .collect()
    }
}

fn photo(dir: &Path, rel: &str) {
    let p = dir.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    image::RgbImage::new(4, 4).save(&p).unwrap();
}

fn change(path: &str, typ: &str, op: &str) -> String {
    format!(r#"{{"path":"{path}","type":"{typ}","op":"{op}","seq":1,"at":"2026-12-13T00:00:00Z"}}"#)
}

fn page(cursor: &str, more: bool, changes: &[String]) -> String {
    format!(
        r#"{{"cursor":"{cursor}","more":{more},"changes":[{}]}}"#,
        changes.join(",")
    )
}

fn indexed(svc: &Service) -> Vec<String> {
    let mut v: Vec<String> = svc
        .index
        .search("", None, 0, 100)
        .unwrap()
        .items
        .into_iter()
        .map(|f| f.path)
        .collect();
    v.sort();
    v
}

async fn setup(fake: &Fake) -> (tempfile::TempDir, Arc<Service>, Feed) {
    let dir = tempfile::tempdir().unwrap();
    let settings = RuntimeSettings {
        roots: vec![RootConfig {
            name: "library".into(),
            path: dir.path().to_path_buf(),
        }],
        watch: WatchSettings::default(),
        scan_interval: Duration::from_secs(3600),
        max_attempts: 3,
        server_url: spawn_mock_phototag_server(&["x", "y"]).await,
        quiet_hours: Vec::new(),
        faces: Default::default(),
    };
    let svc = Service::new(
        Arc::new(Index::open_in_memory().unwrap()),
        ExifTool::new(),
        settings,
        true,
    );
    let cfg = FeedConfig {
        url: fake.start().await,
        token_env: "UNUSED".into(),
        interval_secs: 300,
        roots: BTreeMap::from([("pictures".to_string(), "library".to_string())]),
    };
    let feed = Feed::with_token(svc.clone(), cfg, "secret-token".into()).unwrap();
    (dir, svc, feed)
}

#[tokio::test]
async fn resync_then_changes_pages_and_cursor() {
    let fake = Fake::default();
    let (dir, svc, feed) = setup(&fake).await;
    let d = dir.path();
    photo(d, "a.jpg");
    let p = |rel: &str| d.join(rel).to_string_lossy().into_owned();

    // First poll: no cursor -> resync -> full scan.
    fake.reply(
        200,
        r#"{"resync":true,"reason":"no_cursor","cursor":"r.1"}"#,
    );
    feed.poll_all().await;
    assert_eq!(indexed(&svc), vec![p("a.jpg")]);

    // New file, new folder, a deletion; two pages.
    photo(d, "b.jpg");
    photo(d, "sub/c.jpg");
    std::fs::remove_file(d.join("a.jpg")).unwrap();
    fake.reply(
        200,
        &page(
            "r.3",
            true,
            &[
                change("b.jpg", "file", "changed"),
                change("sub", "dir", "changed"),
            ],
        ),
    );
    fake.reply(
        200,
        &page("r.4", false, &[change("a.jpg", "file", "removed")]),
    );
    feed.poll_all().await;
    assert_eq!(indexed(&svc), vec![p("b.jpg"), p("sub/c.jpg")]);

    let q = fake.queries();
    assert_eq!(q[0], "root=pictures");
    assert_eq!(q[1], "root=pictures&cursor=r.1");
    assert_eq!(q[2], "root=pictures&cursor=r.3");
    assert!(fake
        .requests
        .lock()
        .unwrap()
        .iter()
        .all(|r| r.1 == "Bearer secret-token"));
    let status = svc.status().unwrap().feed.unwrap();
    assert!(status.last_error.is_none());
    assert!(status
        .last_summary
        .unwrap()
        .contains("1 files and 1 folders checked, 1 removed"));

    // Folder removed.
    std::fs::remove_dir_all(d.join("sub")).unwrap();
    fake.reply(200, &page("r.5", false, &[change("sub", "dir", "removed")]));
    feed.poll_all().await;
    assert_eq!(indexed(&svc), vec![p("b.jpg")]);
    assert_eq!(fake.queries()[3], "root=pictures&cursor=r.4");
}

#[tokio::test]
async fn errors_keep_the_cursor_and_show_on_dashboard() {
    let fake = Fake::default();
    let (_dir, svc, feed) = setup(&fake).await;
    fake.reply(
        200,
        r#"{"resync":true,"reason":"no_cursor","cursor":"r.7"}"#,
    );
    feed.poll_all().await;

    fake.reply(503, r#"{"error":"down"}"#);
    feed.poll_all().await;
    let st = svc.status().unwrap().feed.unwrap();
    assert!(st.last_error.unwrap().contains("503"));

    feed.poll_all().await;
    let q = fake.queries();
    assert_eq!(q[1], "root=pictures&cursor=r.7");
    assert_eq!(
        q[2], "root=pictures&cursor=r.7",
        "failed poll must not move the cursor"
    );
    assert!(svc.status().unwrap().feed.unwrap().last_error.is_none());
}

#[tokio::test]
async fn hints_are_checked_against_the_disk() {
    let fake = Fake::default();
    let (dir, svc, feed) = setup(&fake).await;
    let d = dir.path();
    photo(d, "gone.jpg");
    fake.reply(
        200,
        r#"{"resync":true,"reason":"no_cursor","cursor":"r.1"}"#,
    );
    feed.poll_all().await;
    assert_eq!(indexed(&svc).len(), 1);

    // "changed" for a file that's gone by now drops it; ignored paths,
    // other extensions and missing folders do nothing harmful.
    std::fs::remove_file(d.join("gone.jpg")).unwrap();
    std::fs::write(d.join("notes.txt"), "x").unwrap();
    photo(d, "@eaDir/x.jpg/SYNOPHOTO_THUMB_XL.jpg");
    fake.reply(
        200,
        &page(
            "r.2",
            false,
            &[
                change("gone.jpg", "file", "changed"),
                change("notes.txt", "file", "changed"),
                change("@eaDir/x.jpg/SYNOPHOTO_THUMB_XL.jpg", "file", "changed"),
                change("@eaDir", "dir", "changed"),
                change("never-existed", "dir", "changed"),
            ],
        ),
    );
    feed.poll_all().await;
    assert!(indexed(&svc).is_empty(), "{:?}", indexed(&svc));
    assert!(svc.status().unwrap().feed.unwrap().last_error.is_none());
}

#[tokio::test]
async fn cursor_survives_restart() {
    let fake = Fake::default();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("index.db");
    let url = fake.start().await;
    let make = |index: Index| {
        let settings = RuntimeSettings {
            roots: vec![RootConfig {
                name: "library".into(),
                path: dir.path().join("photos"),
            }],
            watch: WatchSettings::default(),
            scan_interval: Duration::from_secs(3600),
            max_attempts: 3,
            server_url: "http://127.0.0.1:9".into(),
            quiet_hours: Vec::new(),
            faces: Default::default(),
        };
        let svc = Service::new(Arc::new(index), ExifTool::new(), settings, true);
        let cfg = FeedConfig {
            url: url.clone(),
            token_env: "UNUSED".into(),
            interval_secs: 300,
            roots: BTreeMap::from([("pictures".to_string(), "library".to_string())]),
        };
        Feed::with_token(svc, cfg, "t".into()).unwrap()
    };
    std::fs::create_dir_all(dir.path().join("photos")).unwrap();
    fake.reply(
        200,
        r#"{"resync":true,"reason":"no_cursor","cursor":"r.9"}"#,
    );
    make(Index::open(&db).unwrap()).poll_all().await;
    make(Index::open(&db).unwrap()).poll_all().await;
    assert_eq!(fake.queries()[1], "root=pictures&cursor=r.9");
}
