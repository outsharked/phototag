mod helpers;

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use helpers::{spawn_mock_phototag_server, spawn_phototag_server};
use phototag_watch::config::{RootConfig, WatchSettings};
use phototag_watch::exif::ExifTool;
use phototag_watch::index::Index;
use phototag_watch::people::FaceList;
use phototag_watch::service::{FaceWork, NameWork, RuntimeSettings, Service};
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
    assert!(body.contains("1 tagged · 2 to do"), "{body}");
    assert!(body.contains("33%") && body.contains("3 files"), "{body}");
    let (_, events) = ui.get("/fragments/events").await;
    let name = ui.service.index.recent_tagged(0, 1).unwrap().items[0]
        .path
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    for list in [&body, &events] {
        assert!(
            list.contains(&format!(">{name}</a> tagged")),
            "which file it was: {list}"
        );
        assert!(!list.contains(" ms<"), "{list}");
    }
}

#[tokio::test]
async fn every_page_shows_what_goes_on_in_the_background() {
    let ui = faces_ui().await;
    for page in ["/", "/people", "/config", "/history", "/search", "/review"] {
        let (_, body) = ui.get(page).await;
        assert!(body.contains(r#"hx-get="/fragments/activity""#), "{page}");
    }
    let (status, body) = ui.get("/fragments/activity").await;
    assert_eq!(status, 200);
    assert!(
        body.contains("Tagging 0%") && body.contains("Faces up to date"),
        "{body}"
    );
    assert!(body.contains(">3 to name</a>"), "{body}");
    ui.post("/faces/pause", &[]).await;
    ui.post("/pause", &[]).await;
    let (_, body) = ui.get("/fragments/activity").await;
    assert!(
        body.contains("Tagging paused") && body.contains("Faces paused"),
        "{body}"
    );
    // Each button says what it's for.
    assert!(
        body.contains(">Resume tagging<") && body.contains(">Resume faces<"),
        "{body}"
    );

    // With faces off, only the tagging is there.
    let mut s = ui.service.settings();
    s.faces.enabled = false;
    ui.service.save_settings(s).unwrap();
    let (_, body) = ui.get("/fragments/activity").await;
    assert!(
        !body.contains("Faces") && !body.contains("to name"),
        "{body}"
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
        if body.contains("Now:") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(body.contains("Now:"), "{body}");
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
    assert!(!page.contains(r#"class="changed""#));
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
    assert!(page.contains("/config/reset/roots"), "{page}");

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
    assert!(!page.contains(r#"class="changed""#));
    assert_eq!(ui.service.settings().roots[0].name, "pictures");
}

#[tokio::test]
async fn one_setting_is_reset_and_the_others_are_left() {
    let ui = ui(1).await;
    let roots = format!("pictures = {}", ui._dir.path().display());
    let url = ui.service.settings().server_url;
    let mut form = config_form(&roots, &url);
    form.retain(|f| f.0 != "max_attempts");
    form.extend([("max_attempts", "7"), ("quiet_hours", "daily 01:00-02:00")]);
    ui.post("/config", &form).await;

    // Typed, but not saved.
    form.retain(|f| f.0 != "extensions");
    form.push(("extensions", "jpg, webp"));
    let (status, page) = ui.post("/config/reset/quiet_hours", &form).await;
    assert_eq!(status, 200);
    let s = ui.service.settings();
    assert!(s.quiet_hours.is_empty());
    assert_eq!(s.max_attempts, 7, "left as it was");
    assert_eq!(s.watch.extensions, ["jpg", "png"], "not saved");
    assert!(page.contains(r#"value="jpg, webp""#), "{page}");
    assert!(!page.contains("/config/reset/quiet_hours"), "{page}");
    assert!(page.contains("/config/reset/max_attempts"), "{page}");
    assert_eq!(ui.post("/config/reset/nothing", &form).await.0, 404);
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

/// The UI over two photos of the same three people, one of them mirrored, with their faces found.
async fn faces_ui() -> Ui {
    let ui = ui_with_server(0, spawn_phototag_server("http://127.0.0.1:9".into()).await).await;
    let photo = include_bytes!("../../server/tests/data/three-faces.jpg");
    std::fs::write(ui._dir.path().join("a.jpg"), photo).unwrap();
    let mirrored = image::load_from_memory(photo).unwrap().fliph();
    mirrored.save(ui._dir.path().join("b.jpg")).unwrap();
    let mut s = ui.service.settings();
    s.faces.enabled = true;
    ui.service.save_settings(s).unwrap();
    ui.service.scan_all().await.unwrap();
    while ui.service.find_faces_in_one().await.unwrap() != FaceWork::Idle {}
    ui
}

async fn write_names(ui: &Ui) {
    while ui.service.write_names_to_one().await.unwrap() != NameWork::Idle {}
}

/// The id of a photo, and its faces from left to right.
fn photo_with_faces(ui: &Ui, name: &str) -> (i64, Vec<i64>) {
    let files = ui.service.index.search("", None, 0, 10).unwrap().items;
    let id = files.iter().find(|f| f.path.ends_with(name)).unwrap().id;
    let faces = ui.service.index.faces_in(id).unwrap();
    (id, faces.iter().map(|f| f.id).collect())
}

fn person_id(ui: &Ui, name: &str) -> i64 {
    let people = ui.service.index.people().unwrap();
    people.iter().find(|p| p.name == name).unwrap().id
}

#[tokio::test]
async fn a_group_is_named_from_the_people_page() {
    let ui = faces_ui().await;
    let (status, body) = ui.get("/people").await;
    assert_eq!(status, 200);
    assert!(
        body.contains(r#"<span id="group-total">3</span> groups"#),
        "{body}"
    );
    let (_, a) = photo_with_faces(&ui, "a.jpg");
    let (_, b) = photo_with_faces(&ui, "b.jpg");

    // Open the group of the person on the left, and name both faces.
    let group = ui.service.index.face(a[0]).unwrap().unwrap().group.unwrap();
    let path = format!("/people/group/{group}");
    let (status, body) = ui.get(&path).await;
    assert_eq!(status, 200);
    assert_eq!(body.matches(" checked>").count(), 2, "{body}");
    let (one, two) = (a[0].to_string(), b[2].to_string());
    let form = [
        ("face", &*one),
        ("face", &*two),
        ("name", "Anna"),
        ("back", &path),
    ];
    let (status, body) = ui.post("/faces/name", &form).await;
    // Its group is gone, so that ends up on the People page.
    assert_eq!(status, 200);
    assert!(body.contains("<strong>Anna</strong>"), "{body}");
    assert!(body.contains(r#"<span id="group-total">2</span> groups"#));
    assert!(
        body.contains(r#"<option value="Anna" data-face=""#),
        "offered for the next one, with a face"
    );

    // The page's script stays where it is, and gets no new page.
    let beth = a[1].to_string();
    let r = ui
        .http
        .post(format!("{}/faces/name", ui.url))
        .header("x-in-place", "1")
        .body(format!("face={beth}&name=Beth"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 204);
    assert!(ui.service.index.people().unwrap().len() == 2);

    write_names(&ui).await;
    assert_eq!(
        ui.service.index.search("anna", None, 0, 9).unwrap().total,
        2
    );
    let (status, body) = ui.get(&format!("/people/{}", person_id(&ui, "Anna"))).await;
    assert_eq!(status, 200);
    assert_eq!(body.matches(r#"name="face""#).count(), 2);

    // The picture of a face, and nothing for a face that isn't there.
    let r = ui
        .http
        .get(format!("{}/face/{one}", ui.url))
        .send()
        .await
        .unwrap();
    assert_eq!(r.headers()["content-type"], "image/jpeg");
    let img = image::load_from_memory(&r.bytes().await.unwrap()).unwrap();
    assert!(img.width() == img.height() && img.width() > 50);
    assert_eq!(ui.get("/face/9999").await.0, 404);
}

#[tokio::test]
async fn bad_requests_change_nothing() {
    let ui = faces_ui().await;
    let (_, a) = photo_with_faces(&ui, "a.jpg");
    let id = a[0].to_string();
    for form in [
        vec![("face", &*id), ("name", "Anna, Beth")],
        vec![("face", &*id), ("name", " ")],
        vec![("name", "Anna")],
        vec![("face", "9999"), ("name", "Anna")],
    ] {
        let (status, body) = ui.post("/faces/name", &form).await;
        assert_eq!(status, 400, "{form:?}");
        assert!(body.contains("Nothing was changed"), "{body}");
    }
    assert_eq!(ui.post("/faces/eat", &[("face", &id)]).await.0, 404);
    assert!(ui.service.index.people().unwrap().is_empty());
}

#[tokio::test]
async fn matches_are_reviewed_one_by_one() {
    let ui = faces_ui().await;
    // So that the other photo's faces are suggestions.
    let mut s = ui.service.settings();
    s.faces.auto_threshold = 1.0;
    ui.service.save_settings(s).unwrap();
    let (_, a) = photo_with_faces(&ui, "a.jpg");
    let (_, b) = photo_with_faces(&ui, "b.jpg");
    for (face, name) in a.iter().zip(["Anna", "Beth", "Carl"]) {
        let form = [("face", &*face.to_string()), ("name", name)];
        assert_eq!(ui.post("/faces/name", &form).await.0, 200);
    }
    let (_, body) = ui.get("/review").await;
    assert!(
        body.contains("Is this Anna?") && body.contains("(3 left)"),
        "{body}"
    );
    assert!(body.contains(&format!("/face/{}", a[0])), "with an example");

    // Skipping goes on to the next; yes, then no.
    let anna = person_id(&ui, "Anna");
    let after = format!("/review?after={anna}-{}", b[2]);
    assert!(body.contains(&format!(r#"href="{after}""#)), "{body}");
    assert!(ui.get(&after).await.1.contains("Is this Beth?"));
    let yes = b[2].to_string();
    let (_, body) = ui
        .post("/faces/confirm", &[("face", &yes), ("back", &after)])
        .await;
    assert!(
        body.contains("Is this Beth?") && body.contains("(2 left)"),
        "{body}"
    );
    let no = b[1].to_string();
    let (_, body) = ui
        .post("/faces/reject", &[("face", &no), ("back", "/review")])
        .await;
    assert!(
        body.contains("Is this Carl?") && body.contains("(1 left)"),
        "{body}"
    );

    let face = |id| ui.service.index.face(id).unwrap().unwrap();
    assert_eq!(face(b[2]).person.as_deref(), Some("Anna"));
    assert_eq!(face(b[1]).person, None);
    let (_, body) = ui.get(&format!("/people/{}", person_id(&ui, "Carl"))).await;
    assert!(body.contains("Is this Carl?"), "{body}");
}

#[tokio::test]
async fn a_rename_reaches_the_photos_and_a_merge_is_asked_about() {
    let ui = faces_ui().await;
    let (id, a) = photo_with_faces(&ui, "a.jpg");
    for (face, name) in a.iter().zip(["Ana", "Beth"]) {
        ui.service.index.name_faces(&[*face], name).unwrap();
    }
    ui.service.faces_changed().await;
    write_names(&ui).await;
    let keywords = || -> Vec<String> {
        let file = ui.service.index.file(id).unwrap().unwrap();
        file.keywords.into_iter().map(|k| k.keyword).collect()
    };
    assert_eq!(keywords(), ["Ana", "Beth"]);

    let path = format!("/people/{}/rename", person_id(&ui, "Ana"));
    let (_, body) = ui.post(&path, &[("name", "Anna")]).await;
    assert!(body.contains("<h1>Anna"), "{body}");
    write_names(&ui).await;
    assert_eq!(keywords(), ["Beth", "Anna"]);

    let (_, body) = ui.post(&path, &[("name", "beth")]).await;
    assert!(body.contains("already somebody called beth"), "{body}");
    assert_eq!(ui.service.index.people().unwrap().len(), 2);
    let (_, body) = ui.post(&path, &[("name", "beth"), ("merge", "yes")]).await;
    assert!(body.contains("<h1>Beth"), "{body}");
    write_names(&ui).await;
    assert_eq!(keywords(), ["Beth"]);
    let file = ui._dir.path().join("a.jpg");
    let on_disk = ui.service.read_file_keywords(&file);
    assert_eq!(on_disk.await.unwrap(), ["Beth"]);
}

#[tokio::test]
async fn faces_are_named_on_the_photo_page() {
    let ui = faces_ui().await;
    let (id, a) = photo_with_faces(&ui, "a.jpg");
    let (_, b) = photo_with_faces(&ui, "b.jpg");
    assert!(ui
        .get(&format!("/photo/{id}"))
        .await
        .1
        .contains(&format!("/photo/{id}/faces")));
    let (_, body) = ui.get(&format!("/photo/{id}/faces")).await;
    assert_eq!(
        body.matches(r#"class="facebox unsure""#).count(),
        3,
        "{body}"
    );

    let face = a[0].to_string();
    let act = |what: &str| format!("/photo/{id}/faces/{what}");
    let (_, body) = ui
        .post(&act("name"), &[("face", &face), ("name", "Anna")])
        .await;
    assert!(body.contains("<strong>Anna</strong>"), "{body}");
    assert!(
        body.contains(r#"<span class="chip face">"#),
        "a keyword already"
    );
    let file = ui._dir.path().join("a.jpg");
    assert_eq!(
        ui.service.read_file_keywords(&file).await.unwrap(),
        ["Anna"]
    );

    let (_, body) = ui
        .post(&act("name"), &[("face", &face), ("name", "a/b")])
        .await;
    assert!(body.contains("Nothing was changed"), "{body}");
    let elsewhere = b[0].to_string();
    let wrong = ui.post(&act("ignore"), &[("face", &elsewhere)]).await;
    assert_eq!(wrong.0, 404, "a face of another photo");

    // Taking out the keyword takes the name off the face too, and it isn't matched again.
    let (_, body) = ui
        .post(&format!("/photo/{id}/remove"), &[("keyword", "anna")])
        .await;
    assert!(!body.contains("<strong>Anna</strong>"), "{body}");
    assert_eq!(ui.service.index.face(a[0]).unwrap().unwrap().person, None);
    let left = ui.service.read_file_keywords(&file).await.unwrap();
    assert_eq!(left, ["phototag:rejected:people/anna"]);

    // Ignored, and put back.
    let (_, body) = ui.post(&act("ignore"), &[("face", &face)]).await;
    assert!(body.contains("Ignored") && body.matches(r#"class="facebox"#).count() == 2);
    assert_eq!(
        ui.service
            .index
            .face_list(FaceList::Ignored, 0, 9)
            .unwrap()
            .total,
        1
    );
    assert_eq!(ui.get("/people/ignored").await.0, 200);
    ui.post("/faces/restore", &[("face", &face)]).await;
    assert_eq!(
        ui.service
            .index
            .face_list(FaceList::Ignored, 0, 9)
            .unwrap()
            .total,
        0
    );
}

#[tokio::test]
async fn faces_are_turned_on_and_paused_from_the_ui() {
    let ui = ui(1).await;
    let (_, body) = ui.get("/people").await;
    assert!(body.contains("It's off."), "{body}");
    assert!(!ui.get("/").await.1.contains("Faces"));
    let roots = format!("pictures = {}", ui._dir.path().display());
    let mut form = config_form(&roots, "http://tagger:8080");
    form.extend([
        ("faces_enabled", "on"),
        ("faces_auto_threshold", "0.3"),
        ("faces_suggest_threshold", "0.4"),
    ]);
    let (_, body) = ui.post("/config", &form).await;
    assert!(
        body.contains("Not saved") && body.contains("Faces: the thresholds"),
        "{body}"
    );
    form.retain(|f| f.0 != "faces_auto_threshold");
    form.push(("faces_auto_threshold", "0.6"));
    ui.post("/config", &form).await;
    let faces = ui.service.settings().faces;
    assert!(faces.enabled);
    assert_eq!((faces.auto_threshold, faces.suggest_threshold), (0.6, 0.4));

    assert!(ui.get("/").await.1.contains("Looked at 0 of 1 photos"));
    let (_, body) = ui.post("/faces/pause", &[]).await;
    assert!(body.contains("Resume faces"), "{body}");
    assert!(ui.service.faces_state().0);
    ui.post("/faces/resume", &[]).await;
    assert!(!ui.service.faces_state().0);
}

#[tokio::test]
async fn a_photo_being_tagged_holds_up_no_other() {
    let ui = faces_ui().await;
    let (a, b) = (
        photo_with_faces(&ui, "a.jpg"),
        photo_with_faces(&ui, "b.jpg"),
    );
    // From here on the tagger accepts the request and never answers.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut s = ui.service.settings();
    s.server_url = format!("http://{}", listener.local_addr().unwrap());
    ui.service.save_settings(s).unwrap();
    let svc = ui.service.clone();
    let worker = tokio::spawn(async move { svc.work_one().await });
    let _held = listener.accept().await.unwrap();
    let busy = ui.service.status().unwrap().current.unwrap().id;
    let (tagging, other) = if busy == a.0 { (a, b) } else { (b, a) };

    let soon = Duration::from_secs(10);
    ui.service.index.name_faces(&other.1[..1], "Anna").unwrap();
    let wrote = tokio::time::timeout(soon, ui.service.write_names_to_one()).await;
    assert_eq!(wrote.expect("held up").unwrap(), NameWork::Written);
    let added = tokio::time::timeout(soon, ui.service.add_keyword(other.0, "moon")).await;
    added.expect("held up").unwrap();

    // The one being tagged has to wait, which the background work doesn't do.
    ui.service
        .index
        .name_faces(&tagging.1[..1], "Beth")
        .unwrap();
    let wrote = tokio::time::timeout(soon, ui.service.write_names_to_one()).await;
    assert_eq!(wrote.expect("held up").unwrap(), NameWork::Busy);
    worker.abort();
    let _ = worker.await;
    write_names(&ui).await;
    let file = ui.service.index.file(tagging.0).unwrap().unwrap();
    assert!(file.keywords.iter().any(|k| k.keyword == "Beth"));
}
