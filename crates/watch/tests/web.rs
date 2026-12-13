mod helpers;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use helpers::spawn_mock_phototag_server;
use phototag_watch::config::{RootConfig, WatchSettings};
use phototag_watch::exif::ExifTool;
use phototag_watch::index::Index;
use phototag_watch::service::{RuntimeSettings, Service};
use phototag_watch::web::{router, WebState};

pub struct Ui {
    pub url: String,
    pub service: Arc<Service>,
    pub http: reqwest::Client,
    _dir: tempfile::TempDir,
    _cache: tempfile::TempDir,
}

pub fn photo(dir: &Path, name: &str) {
    image::RgbImage::new(400, 300)
        .save(dir.join(name))
        .expect("save test image");
}

/// A service over a temp dir with `n` photos, scanned, worker not running,
/// and its UI on a random port.
pub async fn ui(n: usize) -> Ui {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..n {
        photo(dir.path(), &format!("p{i}.jpg"));
    }
    let settings = RuntimeSettings {
        roots: vec![RootConfig {
            name: "pictures".into(),
            path: dir.path().to_path_buf(),
        }],
        watch: WatchSettings::default(),
        scan_interval: Duration::from_secs(3600),
        max_attempts: 3,
        server_url: spawn_mock_phototag_server(&["beach", "dog"]).await,
    };
    let service = Service::new(
        Arc::new(Index::open_in_memory().unwrap()),
        ExifTool::new(),
        settings,
        false,
    );
    service.scan_all().await.unwrap();
    let cache = tempfile::tempdir().unwrap();
    let app = router(WebState::new(service.clone(), cache.path().to_path_buf()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Ui {
        url,
        service,
        http: reqwest::Client::new(),
        _dir: dir,
        _cache: cache,
    }
}

impl Ui {
    pub async fn get(&self, path: &str) -> (u16, String) {
        let r = self
            .http
            .get(format!("{}{path}", self.url))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }

    pub async fn post(&self, path: &str, form: &[(&str, &str)]) -> (u16, String) {
        let r = self
            .http
            .post(format!("{}{path}", self.url))
            .header("content-type", "application/x-www-form-urlencoded")
            .body(encode_form(form))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    }
}

/// application/x-www-form-urlencoded (reqwest's `form` feature isn't enabled).
pub fn encode_form(form: &[(&str, &str)]) -> String {
    fn enc(s: &str) -> String {
        s.bytes()
            .map(|b| match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    (b as char).to_string()
                }
                b' ' => "+".to_string(),
                _ => format!("%{b:02X}"),
            })
            .collect()
    }
    form.iter()
        .map(|(k, v)| format!("{}={}", enc(k), enc(v)))
        .collect::<Vec<_>>()
        .join("&")
}

#[tokio::test]
async fn dashboard_shows_counts_and_activity() {
    let ui = ui(3).await;
    ui.service.work_one().await.unwrap();
    let (status, body) = ui.get("/").await;
    assert_eq!(status, 200);
    assert!(body.contains("Dashboard"));
    assert!(
        body.contains(r#"<div class="n">1</div><div class="l">tagged</div>"#),
        "{body}"
    );
    assert!(body.contains(r#"<div class="n">2</div><div class="l">to do</div>"#));
    assert!(body.contains("33% of 3 files done"));
    assert!(
        body.contains(">tagged</a>"),
        "activity log links the tagged file"
    );
}

#[tokio::test]
async fn pause_and_resume_change_state() {
    let ui = ui(1).await;
    let (_, body) = ui.post("/pause", &[]).await;
    assert!(body.contains("Paused."));
    assert!(ui.service.status().unwrap().paused);
    let (_, body) = ui.post("/resume", &[]).await;
    assert!(!body.contains("Paused."));
    assert!(!ui.service.status().unwrap().paused);
}

#[tokio::test]
async fn status_fragment_and_assets_are_served() {
    let ui = ui(1).await;
    let (status, body) = ui.get("/fragments/status").await;
    assert_eq!(status, 200);
    assert!(!body.contains("<html"), "fragment, not a full page");
    let (status, js) = ui.get("/assets/htmx.min.js").await;
    assert_eq!(status, 200);
    assert!(js.starts_with("var htmx"));
    assert_eq!(ui.get("/assets/style.css").await.0, 200);
}

#[tokio::test]
async fn thumbnails_by_id_only() {
    let ui = ui(1).await;
    let id = ui.service.index.search("", None, 0, 1).unwrap().items[0].id;
    let r = ui
        .http
        .get(format!("{}/thumb/{id}", ui.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    assert_eq!(r.headers()["content-type"], "image/jpeg");
    let img = image::load_from_memory(&r.bytes().await.unwrap()).unwrap();
    assert_eq!(img.width(), 320);
    assert_eq!(ui.get(&format!("/preview/{id}")).await.0, 200);
    assert_eq!(ui.get("/thumb/9999").await.0, 404);
    assert_eq!(ui.get("/thumb/..%2Fetc%2Fpasswd").await.0, 400);
}

#[tokio::test]
async fn history_lists_tagged_newest_first_with_chips() {
    let ui = ui(2).await;
    ui.service.work_one().await.unwrap();
    let (status, body) = ui.get("/history").await;
    assert_eq!(status, 200);
    assert_eq!(body.matches(r#"class="tile""#).count(), 1);
    assert!(body.contains(r#"href="/search?q=beach""#));
    assert!(body.contains(r#"class="chip ai""#));
}

#[tokio::test]
async fn history_pages() {
    let ui = ui(50).await;
    for _ in 0..50 {
        ui.service.work_one().await.unwrap();
    }
    let (_, p1) = ui.get("/history").await;
    assert_eq!(p1.matches(r#"class="tile""#).count(), 48);
    assert!(p1.contains("Page 1 of 2 (50)"));
    assert!(p1.contains(r#"href="/history?page=1""#));
    let (_, p2) = ui.get("/history?page=1").await;
    assert_eq!(p2.matches(r#"class="tile""#).count(), 2);
}

#[tokio::test]
async fn failures_tab_and_retry() {
    let ui = ui(1).await;
    let id = ui.service.index.search("", None, 0, 1).unwrap().items[0].id;
    ui.service
        .index
        .mark_failed(id, "gateway <timeout>", 10)
        .unwrap();

    let (_, body) = ui.get("/history?tab=failures").await;
    assert!(body.contains("Failed and skipped (1)"));
    assert!(
        body.contains("gateway &#60;timeout&#62;") || body.contains("gateway &lt;timeout&gt;"),
        "{body}"
    );
    assert!(body.contains(&format!(r#"hx-post="/retry/{id}""#)));

    let (status, row) = ui.post(&format!("/retry/{id}"), &[]).await;
    assert_eq!(status, 200);
    assert!(row.contains("queued"));
    let f = ui.service.index.file(id).unwrap().unwrap();
    assert_eq!((f.status.as_str(), f.attempts), ("pending", 0));
    assert_eq!(ui.post("/retry/9999", &[]).await.0, 404);
}
