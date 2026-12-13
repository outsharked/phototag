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

use crate::index::{now, Event};
use crate::service::Service;

mod format;
mod thumbs;
pub use format::{ago, duration};
use thumbs::{Kind, Thumbnailer, PLACEHOLDER_SVG};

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
        .route("/pause", post(pause))
        .route("/resume", post(resume))
        .route("/scan", post(scan))
        .route("/thumb/{id}", get(thumb))
        .route("/preview/{id}", get(preview))
        .route("/assets/htmx.min.js", get(htmx_js))
        .route("/assets/style.css", get(style_css))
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
    pub tagged: i64,
    pub pending: i64,
    pub failed: i64,
    pub skipped: i64,
    pub total: i64,
    pub percent: i64,
    pub rate: i64,
    pub eta: String,
    pub paused: bool,
    pub current: Option<CurrentView>,
    pub last_error: Option<String>,
    pub scan_running: bool,
    pub scan_when: String,
    pub scan_summary: Option<String>,
}

pub struct EventView {
    pub when: String,
    pub kind: String,
    pub file_id: Option<i64>,
    pub detail: String,
}

impl From<&Event> for EventView {
    fn from(e: &Event) -> Self {
        EventView {
            when: ago(e.at, now()),
            kind: e.kind.clone(),
            file_id: e.file_id,
            detail: e.detail.clone().unwrap_or_default(),
        }
    }
}

fn status_view(service: &Service) -> WebResult<StatusView> {
    let st = service.status()?;
    let c = &st.counts;
    let done = c.tagged + c.skipped;
    let percent = if c.total() > 0 {
        done * 100 / c.total()
    } else {
        0
    };
    let remaining = c.pending + c.failed;
    let eta = if remaining == 0 {
        "—".to_string()
    } else if st.tagged_last_hour == 0 {
        "?".to_string()
    } else {
        duration(remaining * 3600 / st.tagged_last_hour)
    };
    let t = now();
    Ok(StatusView {
        tagged: c.tagged,
        pending: c.pending,
        failed: c.failed,
        skipped: c.skipped,
        total: c.total(),
        percent,
        rate: st.tagged_last_hour,
        eta,
        paused: st.paused,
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
    })
}

#[derive(Template)]
#[template(path = "dashboard.html")]
struct DashboardPage {
    nav: &'static str,
    s: StatusView,
    events: Vec<EventView>,
}

#[derive(Template)]
#[template(path = "status.html")]
struct StatusFragment {
    s: StatusView,
}

async fn dashboard(State(st): State<WebState>) -> WebResult<Html<String>> {
    let events = st.service.index.recent_events(15)?;
    render(DashboardPage {
        nav: "dashboard",
        s: status_view(&st.service)?,
        events: events.iter().map(EventView::from).collect(),
    })
}

async fn status_fragment(State(st): State<WebState>) -> WebResult<Html<String>> {
    render(StatusFragment {
        s: status_view(&st.service)?,
    })
}

async fn pause(State(st): State<WebState>) -> WebResult<Html<String>> {
    st.service.pause();
    status_fragment(State(st)).await
}

async fn resume(State(st): State<WebState>) -> WebResult<Html<String>> {
    st.service.resume();
    status_fragment(State(st)).await
}

async fn scan(State(st): State<WebState>) -> WebResult<Html<String>> {
    st.service.request_scan();
    // Give the scheduler a moment to flag the scan as running.
    tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    status_fragment(State(st)).await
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
            Ok((
                [
                    (header::CONTENT_TYPE, "image/svg+xml"),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                PLACEHOLDER_SVG,
            )
                .into_response())
        }
    }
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

async fn style_css() -> impl IntoResponse {
    (
        [
            (header::CONTENT_TYPE, "text/css"),
            (header::CACHE_CONTROL, "public, max-age=3600"),
        ],
        include_bytes!("../../assets/style.css").as_slice(),
    )
}
