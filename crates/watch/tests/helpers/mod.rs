#![allow(dead_code)]

use axum::{routing::post, Json, Router};
use phototag_server::config::ServerConfig;
use phototag_server::{build_router, create_app_state};
use serde_json::json;
use tokio::net::TcpListener;

/// Starts a tiny axum server mimicking `phototag-server`'s `POST /tag`,
/// always replying with `keywords`.
pub async fn spawn_mock_phototag_server(keywords: &[&str]) -> String {
    let body = json!({ "keywords": keywords });
    let app = Router::new().route(
        "/tag",
        post(move || {
            let body = body.clone();
            async move { Json(body) }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve mock phototag-server");
    });
    format!("http://{addr}")
}

/// A mock `phototag-server` that answers with `keywords` and `caption`, and records each
/// request's query string (the context phototag-watch sent).
pub async fn spawn_captioning_phototag_server(
    keywords: &[&str],
    caption: &str,
) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    let body = json!({ "keywords": keywords, "caption": caption, "raw": "{\"raw\": true}" });
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen_in = seen.clone();
    let app = Router::new().route(
        "/tag",
        post(move |uri: axum::http::Uri| {
            let body = body.clone();
            let seen = seen_in.clone();
            async move {
                seen.lock()
                    .unwrap()
                    .push(uri.query().unwrap_or("").to_string());
                Json(body)
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve mock") });
    (format!("http://{addr}"), seen)
}

/// See [`spawn_mock_transcriber`].
pub const MUSIC: &str = "1\n00:00:00,000 --> 00:00:02,000\nLa la la\n\n";

/// A mock `phototag-server` whose `POST /transcribe` answers with `srt` (`None`: no speech);
/// counts the requests, and checks each one is a WAV. [`MUSIC`] as `srt`: the server hears music, and
/// says so when asked to skip it.
pub async fn spawn_mock_transcriber(
    srt: Option<&str>,
) -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let text = srt
        .map(|s| {
            s.lines()
                .filter(|l| !l.is_empty() && !l.contains("-->") && l.parse::<u32>().is_err())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default();
    let body = json!({ "srt": srt, "text": text, "language": "english" });
    let is_music = srt == Some(MUSIC);
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count_in = count.clone();
    let app = Router::new()
        .route(
            "/transcribe",
            post(move |uri: axum::http::Uri, wav: axum::body::Bytes| {
                let skip = uri.query() == Some("skip_music=true");
                let body = if is_music && skip {
                    json!({ "srt": null, "text": "", "music": true })
                } else {
                    body.clone()
                };
                let count = count_in.clone();
                async move {
                    assert_eq!(&wav[..4], b"RIFF", "a WAV is sent");
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    Json(body)
                }
            }),
        )
        .layer(axum::extract::DefaultBodyLimit::disable());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve mock") });
    (format!("http://{addr}"), count)
}

/// Starts a mock `phototag-server` whose `POST /tag` always answers with
/// `status` and `body` (for failure and 422 cases).
pub async fn spawn_mock_phototag_server_status(status: u16, body: &str) -> String {
    let body = body.to_string();
    let app = Router::new().route(
        "/tag",
        post(move || {
            let body = body.clone();
            async move { (axum::http::StatusCode::from_u16(status).unwrap(), body) }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve mock") });
    format!("http://{addr}")
}

/// Starts a tiny axum server mimicking an OpenAI-compatible
/// `/chat/completions` endpoint, always replying with `content`.
pub async fn spawn_mock_gateway(content: &str) -> String {
    let content = content.to_string();
    let app = Router::new().route(
        "/chat/completions",
        post(move || {
            let content = content.clone();
            async move {
                Json(json!({
                    "choices": [{ "message": { "content": content } }]
                }))
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve mock gateway")
    });
    format!("http://{addr}")
}

/// Starts a real `phototag-server` pointed at `gateway_url`. Returns its base URL.
pub async fn spawn_phototag_server(gateway_url: String) -> String {
    let config = ServerConfig {
        listen_addr: "127.0.0.1:0".into(),
        gateway_url,
        gateway_model: "test-model".into(),
        gateway_timeout_secs: 5,
        max_edge: 1280,
        prompt: None,
        whisper_url: None,
        whisper_timeout_secs: 5,
    };
    let state = create_app_state(config).await.expect("create_app_state");
    let app = build_router(state);
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve phototag-server")
    });
    format!("http://{addr}")
}
