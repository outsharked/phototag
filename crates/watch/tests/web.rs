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
    ui_with_server(n, spawn_mock_phototag_server(&["beach", "dog"]).await).await
}

pub async fn ui_with_server(n: usize, server_url: String) -> Ui {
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
        server_url,
        quiet_hours: Vec::new(),
        faces: Default::default(),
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
    assert!(body.contains("<strong>Paused</strong>"));
    assert!(ui.service.status().unwrap().paused);
    let (_, body) = ui.post("/resume", &[]).await;
    assert!(!body.contains("<strong>Paused</strong>"));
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
    let r = ui
        .http
        .get(format!("{}/favicon.ico", ui.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert_eq!(r.headers()["content-type"], "image/x-icon");
    assert!(
        r.bytes().await.unwrap().starts_with(&[0, 0, 1, 0]),
        "an ICO file"
    );
    let r = ui
        .http
        .get(format!("{}/apple-touch-icon.png", ui.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    assert_eq!(r.headers()["content-type"], "image/png");
    assert!(
        r.bytes().await.unwrap().starts_with(b"\x89PNG"),
        "a PNG file"
    );
    let (_, page) = ui.get("/").await;
    assert!(page.contains(r#"<link rel="icon" href="/favicon.ico?v="#));
    assert!(page.contains(r#"<link rel="icon" href="/icon-32.png?v="#));
    assert!(page.contains(r#"<link rel="apple-touch-icon" href="/apple-touch-icon.png?v="#));
    let r = ui
        .http
        .get(format!("{}/icon-32.png?v=2", ui.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["content-type"], "image/png");
}

#[tokio::test]
async fn status_shows_a_thumbnail_of_the_photo_being_tagged() {
    // A tagger that accepts the request and never answers, so the file stays "current".
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let mut held = Vec::new();
        loop {
            let (sock, _) = listener.accept().await.unwrap();
            held.push(sock);
        }
    });
    let ui = ui_with_server(1, url).await;
    let svc = ui.service.clone();
    let worker = tokio::spawn(async move { svc.work_one().await });

    let mut body = String::new();
    for _ in 0..50 {
        body = ui.get("/fragments/status").await.1;
        if body.contains("Tagging") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(body.contains("Tagging"), "{body}");
    let id = ui.service.status().unwrap().current.unwrap().id;
    assert!(
        body.contains(&format!(r#"<img src="/thumb/{id}""#)),
        "{body}"
    );
    worker.abort();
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

async fn first_id(ui: &Ui) -> (i64, std::path::PathBuf) {
    let f = ui
        .service
        .index
        .search("", None, 0, 1)
        .unwrap()
        .items
        .remove(0);
    (f.id, f.path.into())
}

#[tokio::test]
async fn photo_page_shows_the_description() {
    let ui = ui(1).await;
    let (id, path) = first_id(&ui).await;
    phototag_watch::exif::write_tags(&path, &["x".to_string()], Some("Picnic by the pond."))
        .await
        .unwrap();
    ui.service.scan_all().await.unwrap();
    let (_, page) = ui.get(&format!("/photo/{id}")).await;
    assert!(page.contains("Picnic by the pond."), "{page}");
}

#[tokio::test]
async fn photo_page_add_and_remove_round_trip() {
    let ui = ui(1).await;
    ui.service.work_one().await.unwrap();
    let (id, path) = first_id(&ui).await;

    let (status, page) = ui.get(&format!("/photo/{id}")).await;
    assert_eq!(status, 200);
    assert!(page.contains("From the model"));
    assert!(page.contains(&format!(r#"src="/preview/{id}""#)));

    let (_, frag) = ui
        .post(&format!("/photo/{id}/add"), &[("keyword", "Sea View")])
        .await;
    assert!(frag.contains("Added by you"));
    assert!(frag.contains("Sea View"));
    let on_disk = phototag_watch::exif::read_keywords(&path).await.unwrap();
    assert!(on_disk.contains(&"Sea View".to_string()));
    assert_eq!(
        ui.service.index.search("sea", None, 0, 10).unwrap().total,
        1
    );

    // Removing a user keyword just removes it (no rejection).
    ui.post(&format!("/photo/{id}/remove"), &[("keyword", "Sea View")])
        .await;
    let on_disk = phototag_watch::exif::read_keywords(&path).await.unwrap();
    assert!(!on_disk
        .iter()
        .any(|k| k.contains("Sea View") || k.contains("sea view")));
    assert_eq!(
        ui.service.index.search("sea", None, 0, 10).unwrap().total,
        0
    );

    // Reserved and malformed keywords are refused with a message.
    let (_, frag) = ui
        .post(&format!("/photo/{id}/add"), &[("keyword", "phototag:v9")])
        .await;
    assert!(frag.contains("Not saved"));
    let (_, frag) = ui
        .post(&format!("/photo/{id}/add"), &[("keyword", "a, b")])
        .await;
    assert!(frag.contains("Not saved"));
}

#[tokio::test]
async fn removing_ai_keyword_rejects_it_through_retag() {
    let ui = ui(1).await;
    ui.service.work_one().await.unwrap();
    let (id, path) = first_id(&ui).await;

    let (_, frag) = ui
        .post(&format!("/photo/{id}/remove"), &[("keyword", "dog")])
        .await;
    assert!(frag.contains("Rejected: dog"), "{frag}");
    let on_disk = phototag_watch::exif::read_keywords(&path).await.unwrap();
    assert!(on_disk.contains(&"phototag:rejected:dog".to_string()));
    assert!(!on_disk.contains(&"dog".to_string()));

    // The mock server returns "beach, dog" again; dog must stay out.
    let (_, msg) = ui.post(&format!("/photo/{id}/retag"), &[]).await;
    assert!(msg.contains("Queued"));
    ui.service.work_one().await.unwrap();
    let on_disk = phototag_watch::exif::read_keywords(&path).await.unwrap();
    assert!(!on_disk.contains(&"dog".to_string()));
    let row = ui.service.index.file(id).unwrap().unwrap();
    assert!(row.keywords.iter().all(|k| k.keyword != "dog"));

    // Adding it back by hand lifts the rejection.
    ui.post(&format!("/photo/{id}/add"), &[("keyword", "dog")])
        .await;
    let on_disk = phototag_watch::exif::read_keywords(&path).await.unwrap();
    assert!(on_disk.contains(&"dog".to_string()));
    assert!(!on_disk.iter().any(|k| k.starts_with("phototag:rejected:")));
}

#[cfg(unix)]
#[tokio::test]
async fn failed_write_leaves_index_unchanged() {
    use std::os::unix::fs::PermissionsExt;
    let ui = ui(1).await;
    ui.service.work_one().await.unwrap();
    let (id, path) = first_id(&ui).await;
    let before: Vec<String> = ui
        .service
        .index
        .file(id)
        .unwrap()
        .unwrap()
        .keywords
        .into_iter()
        .map(|k| k.keyword)
        .collect();

    // exiftool writes a temp file next to the photo, so a read-only
    // directory makes the write fail.
    let dir = path.parent().unwrap().to_path_buf();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    let (_, frag) = ui
        .post(&format!("/photo/{id}/add"), &[("keyword", "kitchen")])
        .await;
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();

    assert!(frag.contains("Not saved"), "{frag}");
    let after: Vec<String> = ui
        .service
        .index
        .file(id)
        .unwrap()
        .unwrap()
        .keywords
        .into_iter()
        .map(|k| k.keyword)
        .collect();
    assert_eq!(before, after);
    assert!(!phototag_watch::exif::read_keywords(&path)
        .await
        .unwrap()
        .contains(&"kitchen".to_string()));
}

#[tokio::test]
async fn unknown_photo_is_404() {
    let ui = ui(0).await;
    assert_eq!(ui.get("/photo/42").await.0, 404);
    assert_eq!(ui.post("/photo/42/retag", &[]).await.0, 404);
}

#[tokio::test]
async fn search_page_filters_and_handles_odd_input() {
    let ui = ui(3).await;
    ui.service.work_one().await.unwrap();

    let (status, body) = ui.get("/search?q=beach").await;
    assert_eq!(status, 200);
    assert!(body.contains("1 photo."), "{body}");
    let (_, body) = ui.get("/search?q=bea*&status=tagged").await;
    assert!(body.contains("1 photo."));
    let (_, body) = ui.get("/search?status=pending").await;
    assert!(body.contains("2 photos."));
    assert!(body.contains(r#"<option value="pending" selected>"#));
    // FTS syntax in the input is just text.
    let (status, body) = ui.get("/search?q=%22(*)%20NEAR%20AND%20OR%20-x").await;
    assert_eq!(status, 200);
    assert!(body.contains("0 photos."));
    // The query box keeps (escaped) user input.
    let (_, body) = ui.get("/search?q=%3Cb%3E").await;
    assert!(!body.contains("<b>"));
}

#[tokio::test]
async fn multi_word_chip_links_to_phrase_search() {
    let ui = ui(1).await;
    ui.service.work_one().await.unwrap();
    let (id, _) = first_id(&ui).await;
    ui.post(&format!("/photo/{id}/add"), &[("keyword", "sea view")])
        .await;
    let (_, page) = ui.get(&format!("/photo/{id}")).await;
    assert!(
        page.contains(r#"href="/search?q=%22sea%20view%22""#),
        "{page}"
    );
    let (_, body) = ui.get("/search?q=%22sea%20view%22").await;
    assert!(body.contains("1 photo."));
}

fn config_form<'a>(roots: &'a str, url: &'a str) -> Vec<(&'a str, &'a str)> {
    vec![
        ("roots", roots),
        ("extensions", "jpg, png"),
        ("scan_interval_hours", "24"),
        ("max_attempts", "3"),
        ("server_url", url),
    ]
}

#[tokio::test]
async fn config_page_validates_and_keeps_input() {
    let ui = ui(1).await;
    let (status, page) = ui.get("/config").await;
    assert_eq!(status, 200);
    assert!(page.contains("from the config file"));
    assert!(!page.contains("changed here"));
    // The mock server has no /config.
    assert!(page.contains("Can't reach phototag-server"));

    let (_, page) = ui
        .post("/config", &config_form("pics = /no/such/dir", "not-a-url"))
        .await;
    assert!(page.contains("Not saved"));
    assert!(page.contains("/no/such/dir"), "typed input is kept");
    assert!(
        page.contains("isn&#39;t a directory") || page.contains("isn&#x27;t a directory"),
        "{page}"
    );
    assert!(
        ui.service.settings().roots[0].path.exists(),
        "nothing applied"
    );
}

#[tokio::test]
async fn config_change_of_root_is_scanned_and_reset_restores() {
    let ui = ui(2).await;
    let other = tempfile::tempdir().unwrap();
    photo(other.path(), "x.jpg");
    tokio::spawn(ui.service.clone().run_scheduler());
    let url = ui.service.settings().server_url;

    let roots = format!("scans = {}", other.path().display());
    let (_, page) = ui.post("/config", &config_form(&roots, &url)).await;
    assert!(page.contains("Saved."), "{page}");
    assert!(page.contains("changed here"));

    // The scheduler rescans: the new root's file arrives, the old root's leave.
    let mut ok = false;
    for _ in 0..50 {
        let all = ui.service.index.search("", None, 0, 10).unwrap();
        if all.total == 1 && all.items[0].path.ends_with("x.jpg") {
            ok = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(ok, "new root was not scanned");

    let (_, page) = ui.post("/config/reset", &[]).await;
    assert!(page.contains("Back to the config file"));
    assert!(!page.contains("changed here"));
    assert_eq!(ui.service.settings().roots[0].name, "pictures");
}

#[tokio::test]
async fn quiet_hours_set_on_the_config_page_show_on_the_dashboard() {
    let ui = ui(1).await;
    let roots = format!(
        "pictures = {}",
        ui.service.settings().roots[0].path.display()
    );
    let url = ui.service.settings().server_url;
    let (_, page) = ui.get("/config").await;
    assert!(page.contains("The service's clock"), "{page}");

    let mut form = config_form(&roots, &url);
    form.push(("quiet_hours", "lunchtime"));
    let (_, page) = ui.post("/config", &form).await;
    assert!(page.contains("Not saved"), "a bad window is refused");

    let mut form = config_form(&roots, &url);
    form.push(("quiet_hours", "every day 0:00-24:00"));
    let (_, page) = ui.post("/config", &form).await;
    assert!(page.contains("Saved."), "{page}");
    assert!(
        page.contains("daily 00:00-24:00"),
        "shown in its canonical form"
    );
    let (_, status) = ui.get("/fragments/status").await;
    assert!(status.contains("Quiet hours"), "{status}");
    assert!(status.contains("Run now"), "{status}");

    let (_, status) = ui.post("/quiet/override", &[]).await;
    assert!(status.contains("Quiet hours overridden until"), "{status}");
    assert!(status.contains("Quiet again"), "{status}");
    let (_, status) = ui.post("/quiet/restore", &[]).await;
    assert!(status.contains("Run now"), "quiet again: {status}");

    ui.post("/pause", &[]).await;
    let (_, status) = ui.get("/fragments/status").await;
    assert!(
        status.contains("until you resume"),
        "a pause shows over quiet hours"
    );
}

#[tokio::test]
async fn config_page_shows_server_info() {
    let ui = ui(1).await;
    let gateway = helpers::spawn_mock_gateway("x, y").await;
    let server = helpers::spawn_phototag_server(gateway).await;
    let mut s = ui.service.settings();
    s.server_url = server;
    ui.service.set_settings(s);
    let (_, page) = ui.get("/config").await;
    assert!(page.contains("<code>test-model</code>"), "{page}");
    assert!(page.contains("1280 px"));
}
