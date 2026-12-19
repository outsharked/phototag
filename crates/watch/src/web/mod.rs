//! The web UI served by `--serve`: server-rendered HTML (askama) with htmx
//! for the live parts. Files are only ever addressed by index id, never by a
//! path from the browser.

use std::sync::Arc;

use askama::Template;
use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Router,
};

use crate::index::{now, Event, FileRow, Page};
use crate::service::Service;
use crate::settings::{Overrides, SettingsForm};

mod format;
mod people;
mod thumbs;
pub use format::{ago, duration, file_name, percent, url_encode, Num};
use thumbs::{Kind, Thumbnailer, PLACEHOLDER_SVG};

/// Added to the addresses of scripts and styles, so a new version isn't mixed with cached old ones.
pub const ASSETS: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone)]
pub struct WebState {
    pub service: Arc<Service>,
    thumbs: Arc<Thumbnailer>,
}

impl WebState {
    /// `cache_dir` holds generated thumbnails and previews.
    pub fn new(service: Arc<Service>, cache_dir: std::path::PathBuf) -> WebState {
        WebState {
            service,
            thumbs: Arc::new(Thumbnailer::new(cache_dir)),
        }
    }
}

pub fn router(state: WebState) -> Router {
    Router::new()
        .route("/", get(dashboard))
        .route("/fragments/status", get(status_fragment))
        .route("/fragments/activity", get(activity_fragment))
        .route("/fragments/events", get(events_fragment))
        .route("/pause", post(pause))
        .route("/resume", post(resume))
        .route("/quiet/override", post(override_quiet))
        .route("/quiet/restore", post(restore_quiet))
        .route("/scan", post(scan))
        .route("/config", get(config_page).post(save_config))
        .route("/config/reset", post(reset_config))
        .route("/config/reset/{field}", post(reset_field))
        .route("/history", get(history))
        .route("/search", get(search))
        .route("/retry/{id}", post(retry))
        .route("/photo/{id}", get(photo))
        .route("/photo/{id}/add", post(add_keyword))
        .route("/photo/{id}/remove", post(remove_keyword))
        .route("/photo/{id}/retag", post(retag))
        .route("/thumb/{id}", get(thumb))
        .route("/preview/{id}", get(preview))
        .route("/assets/htmx.min.js", get(htmx_js))
        .route("/assets/style.css", get(style_css))
        .route("/assets/faces.js", get(faces_js))
        .route("/assets/app.js", get(app_js))
        .merge(people::routes())
        .route("/favicon.ico", get(favicon))
        .route("/apple-touch-icon.png", get(touch_icon))
        .route("/icon-32.png", get(icon_32))
        .with_state(state)
}

/// An error page; the UI shows the message rather than a bare 500.
pub struct WebError(anyhow::Error);

impl<E: Into<anyhow::Error>> From<E> for WebError {
    fn from(e: E) -> Self {
        WebError(e.into())
    }
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        tracing::error!("web error: {:#}", self.0);
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            Html(format!(
                "<p>Error: {}</p>",
                html_escape(&format!("{:#}", self.0))
            )),
        )
            .into_response()
    }
}

type WebResult<T> = Result<T, WebError>;

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn render(t: impl Template) -> WebResult<Html<String>> {
    Ok(Html(t.render()?))
}

// ---------- dashboard ----------

pub struct CurrentView {
    pub id: i64,
    pub path: String,
    pub elapsed: String,
}

pub struct StatusView {
    /// How it's going in a few words, and the colour of the dot in front of them.
    pub line: String,
    pub dot: &'static str,
    pub tagged: Num,
    pub pending: Num,
    pub failed: Num,
    pub skipped: Num,
    pub total: Num,
    pub percent: String,
    /// For the bar.
    pub width: i64,
    /// "12 days left at 110 an hour".
    pub pace: Option<String>,
    pub paused: bool,
    /// In quiet hours: when they end.
    pub quiet_until: Option<String>,
    /// Quiet hours overridden with "Run now": when the override ends.
    pub quiet_override_until: Option<String>,
    pub current: Option<CurrentView>,
    pub last_error: Option<String>,
    pub scan_running: bool,
    pub scan_when: String,
    pub scan_summary: Option<String>,
    /// "Change feed: ..." line, when a feed is configured.
    pub feed: Option<String>,
    pub feed_error: Option<String>,
}

pub struct EventView {
    pub when: String,
    pub kind: String,
    pub file_id: Option<i64>,
    /// The file's name, where the list is about more than one file.
    pub file: Option<String>,
    pub detail: String,
}

impl From<&Event> for EventView {
    fn from(e: &Event) -> Self {
        EventView {
            when: ago(e.at, now()),
            kind: match e.kind.as_str() {
                "people" => "people:".to_string(),
                kind => kind.to_string(),
            },
            file_id: e.file_id,
            file: None,
            detail: e.detail.as_deref().map(event_detail).unwrap_or_default(),
        }
    }
}

/// Events keep how long something took as "37843 ms"; nobody wants to read that.
fn event_detail(detail: &str) -> String {
    match detail
        .strip_suffix(" ms")
        .and_then(|n| n.parse::<i64>().ok())
    {
        Some(ms) => format!("took {}", duration((ms + 500) / 1000)),
        None => detail.to_string(),
    }
}

fn status_view(service: &Service) -> WebResult<StatusView> {
    let st = service.status()?;
    let c = &st.counts;
    let done = c.tagged + c.skipped;
    let remaining = c.pending + c.failed;
    // Known once enough has been tagged lately.
    let eta = st
        .tagged_per_hour
        .filter(|r| *r > 0 && remaining > 0)
        .map(|r| (duration(remaining * 3600 / r), Num(r)));
    let t = now();
    let percent = percent(done, c.total());
    let (line, dot) = if st.paused {
        ("Tagging paused".to_string(), "off")
    } else if let Some(until) = &st.quiet_until {
        (format!("Tagging quiet until {until}"), "off")
    } else if c.pending == 0 && st.current.is_none() {
        ("Tagging up to date".to_string(), "done")
    } else if let Some((left, _)) = &eta {
        (format!("Tagging {percent} · {left} left"), "on")
    } else {
        (format!("Tagging {percent}"), "on")
    };
    Ok(StatusView {
        line,
        dot: if st.last_worker_error.is_some() {
            "bad"
        } else {
            dot
        },
        tagged: Num(c.tagged),
        pending: Num(c.pending),
        failed: Num(c.failed),
        skipped: Num(c.skipped),
        total: Num(c.total()),
        percent,
        width: done * 100 / c.total().max(1),
        pace: eta.map(|(left, rate)| format!("{left} left at {rate} an hour")),
        paused: st.paused,
        quiet_until: st.quiet_until,
        quiet_override_until: st.quiet_override_until,
        current: st.current.map(|cur| CurrentView {
            id: cur.id,
            path: cur.path,
            elapsed: duration(t - cur.started),
        }),
        last_error: st.last_worker_error,
        scan_running: st.scan.running,
        scan_when: st
            .scan
            .last_finished
            .map(|at| ago(at, t))
            .unwrap_or_else(|| "never".into()),
        scan_summary: st.scan.last_summary,
        feed: st.feed.as_ref().map(|f| match f.last_poll {
            None => "Change feed: waiting for the first poll".to_string(),
            Some(at) => format!(
                "Change feed: last poll {}{}",
                ago(at, t),
                f.last_summary
                    .as_ref()
                    .map(|s| format!(" ({s})"))
                    .unwrap_or_default()
            ),
        }),
        feed_error: st.feed.and_then(|f| f.last_error),
    })
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct DashboardPage {
    nav: &'static str,
    s: StatusView,
    f: people::FacesStatusView,
    events: Vec<EventView>,
}

/// Everything that goes on in the background, with its controls: on the dashboard, and in the
/// panel behind the header's activity line.
#[derive(Template)]
#[template(path = "jobs.html")]
struct JobsFragment {
    s: StatusView,
    f: people::FacesStatusView,
}

/// The activity line in the header of every page, and the panel behind it.
#[derive(Template)]
#[template(path = "activity.html")]
struct ActivityFragment {
    s: StatusView,
    f: people::FacesStatusView,
}

#[derive(Template)]
#[template(path = "events.html")]
struct EventsFragment {
    events: Vec<EventView>,
}

fn recent_events(index: &crate::index::Index) -> WebResult<Vec<EventView>> {
    let mut views = Vec::new();
    for e in index.recent_events(15)? {
        let mut view = EventView::from(&e);
        if let Some(id) = e.file_id {
            view.file = index.file(id)?.map(|f| file_name(&f.path));
        }
        views.push(view);
    }
    Ok(views)
}

async fn dashboard(State(st): State<WebState>) -> WebResult<Html<String>> {
    render(DashboardPage {
        nav: "dashboard",
        s: status_view(&st.service)?,
        f: people::faces_status(&st)?,
        events: recent_events(&st.service.index)?,
    })
}

async fn status_fragment(State(st): State<WebState>) -> WebResult<Html<String>> {
    render(JobsFragment {
        s: status_view(&st.service)?,
        f: people::faces_status(&st)?,
    })
}

async fn activity_fragment(State(st): State<WebState>) -> WebResult<Html<String>> {
    render(ActivityFragment {
        s: status_view(&st.service)?,
        f: people::faces_status(&st)?,
    })
}

async fn events_fragment(State(st): State<WebState>) -> WebResult<Html<String>> {
    render(EventsFragment {
        events: recent_events(&st.service.index)?,
    })
}

/// The state after a button was pressed; the page's other views of it are told to refresh.
async fn changed_status(st: WebState) -> WebResult<Response> {
    let html = status_fragment(State(st)).await?;
    Ok(([("HX-Trigger", "activity")], html).into_response())
}

async fn pause(State(st): State<WebState>) -> WebResult<Response> {
    st.service.pause();
    changed_status(st).await
}

async fn resume(State(st): State<WebState>) -> WebResult<Response> {
    st.service.resume();
    changed_status(st).await
}

async fn override_quiet(State(st): State<WebState>) -> WebResult<Response> {
    st.service.override_quiet(jiff::Zoned::now().datetime());
    changed_status(st).await
}

async fn restore_quiet(State(st): State<WebState>) -> WebResult<Response> {
    st.service.end_quiet_override();
    changed_status(st).await
}

async fn scan(State(st): State<WebState>) -> WebResult<Response> {
    st.service.request_scan();
    // Give the scheduler a moment to flag the scan as running.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    changed_status(st).await
}

// ---------- shared views ----------

const PER_PAGE: i64 = 48;

pub struct ChipView {
    pub text: String,
    pub href: String,
    pub source: &'static str,
}

pub struct TileView {
    pub id: i64,
    pub path: String,
    pub name: String,
    pub when: String,
    pub chips: Vec<ChipView>,
}

pub fn chips(row: &FileRow) -> Vec<ChipView> {
    row.keywords
        .iter()
        .map(|k| ChipView {
            text: k.keyword.clone(),
            href: format!(
                "/search?q={}",
                url_encode(&crate::index::keyword_query(&k.keyword))
            ),
            source: k.source.as_str(),
        })
        .collect()
}

fn tile(row: &FileRow, t: i64) -> TileView {
    TileView {
        id: row.id,
        path: row.path.clone(),
        name: file_name(&row.path),
        when: row
            .tagged_at
            .map(|at| format!("tagged {}", ago(at, t)))
            .unwrap_or_default(),
        chips: chips(row),
    }
}

pub struct Pager {
    pub page: i64,
    pub pages: i64,
    pub total: i64,
    pub prev: Option<String>,
    pub next: Option<String>,
}

/// `page` is 0-based; `href(n)` builds the link for page n.
fn pager<T>(p: &Page<T>, page: i64, per_page: i64, href: impl Fn(i64) -> String) -> Pager {
    let pages = ((p.total + per_page - 1) / per_page).max(1);
    Pager {
        page: page + 1,
        pages,
        total: p.total,
        prev: (page > 0).then(|| href(page - 1)),
        next: (page + 1 < pages).then(|| href(page + 1)),
    }
}

// ---------- history ----------

#[derive(serde::Deserialize, Default)]
struct HistoryQuery {
    tab: Option<String>,
    page: Option<i64>,
}

pub struct FailureView {
    pub id: i64,
    pub path: String,
    pub status: &'static str,
    pub attempts: i64,
    pub when: String,
    pub error: String,
}

#[derive(Template)]
#[template(path = "history.html")]
struct HistoryPage {
    nav: &'static str,
    tab: &'static str,
    tiles: Vec<TileView>,
    failures: Vec<FailureView>,
    failure_total: i64,
    pager: Pager,
}

async fn history(
    State(st): State<WebState>,
    axum::extract::Query(q): axum::extract::Query<HistoryQuery>,
) -> WebResult<Html<String>> {
    let page = q.page.unwrap_or(0).max(0);
    let index = &st.service.index;
    let t = now();
    let failures_page = index.failures(
        if q.tab.as_deref() == Some("failures") {
            page
        } else {
            0
        },
        PER_PAGE,
    )?;
    let failure_total = failures_page.total;
    if q.tab.as_deref() == Some("failures") {
        let pg = pager(&failures_page, page, PER_PAGE, |n| {
            format!("/history?tab=failures&page={n}")
        });
        let failures = failures_page
            .items
            .iter()
            .map(|f| FailureView {
                id: f.id,
                path: f.path.clone(),
                status: f.status.as_str(),
                attempts: f.attempts,
                when: f.last_attempt.map(|at| ago(at, t)).unwrap_or_default(),
                error: f.last_error.clone().unwrap_or_default(),
            })
            .collect();
        return render(HistoryPage {
            nav: "history",
            tab: "failures",
            tiles: Vec::new(),
            failures,
            failure_total,
            pager: pg,
        });
    }
    let tagged = index.recent_tagged(page, PER_PAGE)?;
    render(HistoryPage {
        nav: "history",
        tab: "tagged",
        tiles: tagged.items.iter().map(|r| tile(r, t)).collect(),
        failures: Vec::new(),
        failure_total,
        pager: pager(&tagged, page, PER_PAGE, |n| format!("/history?page={n}")),
    })
}

/// Puts a failed or skipped file back in the queue; replaces its table row.
async fn retry(State(st): State<WebState>, Path(id): Path<i64>) -> WebResult<Response> {
    let Some(file) = st.service.index.file(id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    st.service.index.retry(id)?;
    st.service.index.log_event(Some(id), "retry", None)?;
    st.service.poke_worker();
    Ok(Html(format!(
        r#"<tr id="f{id}"><td><a class="path" href="/photo/{id}">{}</a></td><td colspan="5" class="muted">queued for another try</td></tr>"#,
        html_escape(&file.path)
    ))
    .into_response())
}

// ---------- search ----------

#[derive(serde::Deserialize, Default)]
struct SearchQuery {
    q: Option<String>,
    status: Option<String>,
    page: Option<i64>,
}

pub struct StatusOption {
    pub value: &'static str,
    pub label: &'static str,
    pub selected: bool,
}

#[derive(Template)]
#[template(path = "search.html")]
struct SearchPage {
    nav: &'static str,
    q: String,
    statuses: Vec<StatusOption>,
    tiles: Vec<TileView>,
    pager: Pager,
}

async fn search(
    State(st): State<WebState>,
    axum::extract::Query(q): axum::extract::Query<SearchQuery>,
) -> WebResult<Html<String>> {
    let query = q.q.unwrap_or_default();
    let status_str = q.status.unwrap_or_default();
    let status = crate::index::Status::parse(&status_str);
    let page = q.page.unwrap_or(0).max(0);
    let results = st.service.index.search(&query, status, page, PER_PAGE)?;
    let t = now();
    let base = format!(
        "/search?q={}&status={}",
        url_encode(&query),
        url_encode(status.map(|s| s.as_str()).unwrap_or(""))
    );
    let statuses = [
        ("", "Any status"),
        ("tagged", "Tagged"),
        ("pending", "To do"),
        ("failed", "Failed"),
        ("skipped", "Skipped"),
    ]
    .into_iter()
    .map(|(value, label)| StatusOption {
        value,
        label,
        selected: status.map(|s| s.as_str()).unwrap_or("") == value,
    })
    .collect();
    render(SearchPage {
        nav: "search",
        tiles: results.items.iter().map(|r| tile(r, t)).collect(),
        pager: pager(&results, page, PER_PAGE, |n| format!("{base}&page={n}")),
        statuses,
        q: query,
    })
}

// ---------- config ----------

/// Which settings were changed here and so differ from the config file.
pub struct Changed {
    pub roots: bool,
    pub extensions: bool,
    pub media_extensions: bool,
    pub ignore: bool,
    pub scan_interval: bool,
    pub max_attempts: bool,
    pub server_url: bool,
    pub quiet_hours: bool,
    pub faces: bool,
}

#[derive(Template)]
#[template(path = "config.html")]
struct ConfigPage {
    nav: &'static str,
    form: SettingsForm,
    changed: Changed,
    has_overrides: bool,
    errors: Vec<String>,
    message: Option<&'static str>,
    server: Result<phototag_common::ServerInfo, String>,
    /// The service's local time, which quiet hours follow.
    local_time: String,
}

async fn server_info(url: &str) -> Result<phototag_common::ServerInfo, String> {
    let fetch = async {
        let r = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(3))
            .build()?
            .get(format!("{}/config", url.trim_end_matches('/')))
            .send()
            .await?
            .error_for_status()?;
        r.json::<phototag_common::ServerInfo>().await
    };
    fetch.await.map_err(|e| e.to_string())
}

async fn config_view(
    st: &WebState,
    form: SettingsForm,
    errors: Vec<String>,
    message: Option<&'static str>,
) -> WebResult<Html<String>> {
    let base = st.service.base_settings();
    let current = st.service.settings();
    let o = Overrides::diff(base, &current);
    render(ConfigPage {
        nav: "config",
        changed: Changed {
            roots: o.roots.is_some(),
            extensions: o.extensions.is_some(),
            media_extensions: o.media_extensions.is_some(),
            ignore: o.ignore.is_some(),
            scan_interval: o.scan_interval_secs.is_some(),
            max_attempts: o.max_attempts.is_some(),
            server_url: o.server_url.is_some(),
            quiet_hours: o.quiet_hours.is_some(),
            faces: o.faces_enabled.is_some()
                || o.faces_auto_threshold.is_some()
                || o.faces_suggest_threshold.is_some(),
        },
        local_time: jiff::Zoned::now().strftime("%a %H:%M %Z").to_string(),
        has_overrides: o != Overrides::default(),
        server: server_info(&current.server_url).await,
        form,
        errors,
        message,
    })
}

async fn config_page(State(st): State<WebState>) -> WebResult<Html<String>> {
    let form = SettingsForm::from_settings(&st.service.settings());
    config_view(&st, form, Vec::new(), None).await
}

async fn save_config(
    State(st): State<WebState>,
    axum::Form(form): axum::Form<SettingsForm>,
) -> WebResult<Html<String>> {
    match form.validate(st.service.base_settings()) {
        Ok(wanted) => {
            st.service.save_settings(wanted)?;
            let form = SettingsForm::from_settings(&st.service.settings());
            config_view(&st, form, Vec::new(), Some("Saved.")).await
        }
        // Keep what was typed so it can be fixed.
        Err(errors) => config_view(&st, form, errors, None).await,
    }
}

async fn reset_config(State(st): State<WebState>) -> WebResult<Html<String>> {
    st.service
        .save_settings(st.service.base_settings().clone())?;
    let form = SettingsForm::from_settings(&st.service.settings());
    config_view(
        &st,
        form,
        Vec::new(),
        Some("Back to the config file's values."),
    )
    .await
}

/// Puts one setting back to what the config file says. What else was typed stays in the form,
/// unsaved.
async fn reset_field(
    State(st): State<WebState>,
    Path(field): Path<String>,
    axum::Form(mut form): axum::Form<SettingsForm>,
) -> WebResult<Response> {
    let base = st.service.base_settings();
    let mut s = st.service.settings();
    if !form.reset(&field, base, &mut s) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    st.service.save_settings(s)?;
    let message = Some("Back to the config file's value. Other changes on this page aren't saved until you save them.");
    Ok(config_view(&st, form, Vec::new(), message)
        .await?
        .into_response())
}

// ---------- photo page ----------

pub struct ChipGroup {
    pub label: &'static str,
    pub chips: Vec<ChipView>,
}

#[derive(Template)]
#[template(path = "keywords.html")]
struct KeywordsFragment {
    id: i64,
    groups: Vec<ChipGroup>,
    rejected: Vec<String>,
    kw_error: Option<String>,
}

#[derive(Template)]
#[template(path = "photo.html")]
struct PhotoPage {
    nav: &'static str,
    id: i64,
    path: String,
    name: String,
    status: &'static str,
    marker: Option<String>,
    size: String,
    modified: String,
    took: Option<String>,
    error: Option<String>,
    description: Option<String>,
    has_faces: bool,
    events: Vec<EventView>,
    groups: Vec<ChipGroup>,
    rejected: Vec<String>,
    kw_error: Option<String>,
}

fn groups(row: &FileRow) -> Vec<ChipGroup> {
    let all = chips(row);
    let pick = |sources: &[&str]| -> Vec<ChipView> {
        all.iter()
            .filter(|c| sources.contains(&c.source))
            .map(|c| ChipView {
                text: c.text.clone(),
                href: c.href.clone(),
                source: c.source,
            })
            .collect()
    };
    vec![
        ChipGroup {
            label: "From the model",
            chips: pick(&["ai"]),
        },
        ChipGroup {
            label: "People",
            chips: pick(&["face"]),
        },
        ChipGroup {
            label: "Added by you",
            chips: pick(&["user"]),
        },
        ChipGroup {
            label: "Already on the file",
            chips: pick(&["existing", "file"]),
        },
    ]
}

/// Rejections live only in the file (the index hides phototag entries).
async fn rejected(st: &WebState, path: &str) -> Vec<String> {
    match st
        .service
        .read_file_keywords(std::path::Path::new(path))
        .await
    {
        Ok(kws) => kws
            .iter()
            .filter_map(|k| crate::pipeline::parse_rejected(k).map(str::to_string))
            .collect(),
        Err(_) => Vec::new(),
    }
}

fn human_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.1} GB", b / 1e9)
    } else if b >= 1e6 {
        format!("{:.1} MB", b / 1e6)
    } else {
        format!("{:.0} kB", b / 1e3)
    }
}

async fn photo(State(st): State<WebState>, Path(id): Path<i64>) -> WebResult<Response> {
    let Some(f) = st.service.index.file(id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let t = now();
    let events = st.service.index.events_for(id, 30)?;
    let page = PhotoPage {
        nav: "",
        id,
        name: file_name(&f.path),
        status: f.status.as_str(),
        marker: f.marker.clone(),
        size: human_size(f.size),
        modified: ago(f.mtime, t),
        took: f
            .duration_ms
            .map(|ms| format!("{:.1} s", ms as f64 / 1000.0)),
        error: f.last_error.clone(),
        description: f.description.clone(),
        has_faces: !st.service.index.faces_in(id)?.is_empty(),
        events: events.iter().map(EventView::from).collect(),
        groups: groups(&f),
        rejected: rejected(&st, &f.path).await,
        kw_error: None,
        path: f.path,
    };
    Ok(render(page)?.into_response())
}

#[derive(serde::Deserialize)]
struct KeywordForm {
    keyword: String,
}

/// The keyword card; `None` if there's no such photo.
async fn keywords_html(
    st: &WebState,
    id: i64,
    kw_error: Option<String>,
) -> WebResult<Option<String>> {
    let Some(f) = st.service.index.file(id)? else {
        return Ok(None);
    };
    let card = KeywordsFragment {
        id,
        groups: groups(&f),
        rejected: rejected(st, &f.path).await,
        kw_error,
    };
    Ok(Some(card.render()?))
}

/// The keyword card, and the faces along with it: taking out a name changes both.
async fn keywords_fragment(
    st: &WebState,
    id: i64,
    kw_error: Option<String>,
) -> WebResult<Response> {
    let Some(card) = keywords_html(st, id, kw_error).await? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    let faces = people::photo_faces(st, id, None)?.unwrap_or_default();
    Ok(Html(card + &faces).into_response())
}

/// Edits answer with the refreshed keyword card; a failed write shows its
/// error there and leaves everything as it was.
async fn add_keyword(
    State(st): State<WebState>,
    Path(id): Path<i64>,
    axum::Form(form): axum::Form<KeywordForm>,
) -> WebResult<Response> {
    let err = st.service.add_keyword(id, &form.keyword).await.err();
    keywords_fragment(&st, id, err.map(|e| format!("Not saved: {e:#}"))).await
}

async fn remove_keyword(
    State(st): State<WebState>,
    Path(id): Path<i64>,
    axum::Form(form): axum::Form<KeywordForm>,
) -> WebResult<Response> {
    let err = st.service.remove_keyword(id, &form.keyword).await.err();
    keywords_fragment(&st, id, err.map(|e| format!("Not saved: {e:#}"))).await
}

async fn retag(State(st): State<WebState>, Path(id): Path<i64>) -> WebResult<Response> {
    if st.service.index.file(id)?.is_none() {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    st.service.retag(id)?;
    Ok(Html("Queued: it's next in line.").into_response())
}

// ---------- thumbnails ----------

async fn thumb(State(st): State<WebState>, Path(id): Path<i64>) -> WebResult<Response> {
    image_response(&st, Kind::Thumb, id).await
}

async fn preview(State(st): State<WebState>, Path(id): Path<i64>) -> WebResult<Response> {
    image_response(&st, Kind::Preview, id).await
}

/// Only ids from the index are accepted; the browser never names a path.
async fn image_response(st: &WebState, kind: Kind, id: i64) -> WebResult<Response> {
    let Some(file) = st.service.index.file(id)? else {
        return Ok(StatusCode::NOT_FOUND.into_response());
    };
    match st
        .thumbs
        .get(
            kind,
            id,
            std::path::Path::new(&file.path),
            file.mtime,
            file.size,
        )
        .await
    {
        Ok(bytes) => Ok((
            [
                (header::CONTENT_TYPE, "image/jpeg"),
                (header::CACHE_CONTROL, "private, max-age=3600"),
            ],
            bytes,
        )
            .into_response()),
        Err(e) => {
            tracing::debug!(path = file.path, "no thumbnail: {e:#}");
            Ok(placeholder())
        }
    }
}

fn placeholder() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        PLACEHOLDER_SVG,
    )
        .into_response()
}

// ---------- static assets ----------

async fn htmx_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_bytes!("../../assets/htmx.min.js").as_slice(),
    )
}

async fn favicon() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/x-icon"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_bytes!("../../assets/favicon.ico").as_slice(),
    )
}

async fn touch_icon() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_bytes!("../../assets/apple-touch-icon.png").as_slice(),
    )
}

async fn icon_32() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "image/png"),
            (header::CACHE_CONTROL, "public, max-age=86400"),
        ],
        include_bytes!("../../assets/icon-32.png").as_slice(),
    )
}

async fn faces_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        include_bytes!("../../assets/faces.js").as_slice(),
    )
}

async fn app_js() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/javascript"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        include_bytes!("../../assets/app.js").as_slice(),
    )
}

async fn style_css() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/css"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        include_bytes!("../../assets/style.css").as_slice(),
    )
}
