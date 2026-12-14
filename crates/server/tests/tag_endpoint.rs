mod helpers;

use helpers::{spawn_failing_gateway, spawn_mock_gateway};
use phototag_common::TagResponse;
use phototag_server::config::ServerConfig;
use phototag_server::{build_router, create_app_state};
use tokio::net::TcpListener;

fn tiny_jpeg() -> Vec<u8> {
    let mut out = std::io::Cursor::new(Vec::new());
    image::RgbImage::new(4, 4)
        .write_to(&mut out, image::ImageFormat::Jpeg)
        .expect("encode jpeg");
    out.into_inner()
}

async fn spawn_phototag_server(gateway_url: String) -> String {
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
            .expect("serve phototag-server");
    });
    format!("http://{addr}")
}

#[tokio::test]
async fn tag_endpoint_returns_keywords_on_success() {
    let gateway_url = spawn_mock_gateway("dog, beach, sunset").await;
    let server_url = spawn_phototag_server(gateway_url).await;

    let client = reqwest::Client::new();
    let response = client
        .post(format!("{server_url}/tag"))
        .header("content-type", "image/jpeg")
        .body(tiny_jpeg())
        .send()
        .await
        .expect("POST /tag");

    assert_eq!(response.status(), 200);
    let body: TagResponse = response.json().await.expect("parse response");
    assert_eq!(body.keywords, vec!["dog", "beach", "sunset"]);
}

#[tokio::test]
async fn tag_endpoint_passes_the_files_context_and_returns_the_caption() {
    let (gateway_url, seen) = helpers::spawn_recording_gateway(
        r#"{"caption": "A dog on a beach.", "keywords": ["dog", "beach"]}"#,
    )
    .await;
    let server_url = spawn_phototag_server(gateway_url).await;

    let response = reqwest::Client::new()
        .post(format!(
            "{server_url}/tag?folder=2014%2FLisbon%20trip&taken=2014-07"
        ))
        .header("content-type", "image/jpeg")
        .body(tiny_jpeg())
        .send()
        .await
        .expect("POST /tag");

    assert_eq!(response.status(), 200);
    let body: TagResponse = response.json().await.expect("parse response");
    assert_eq!(body.caption.as_deref(), Some("A dog on a beach."));
    let req = seen.lock().unwrap().clone().expect("a request");
    let text = req["messages"][0]["content"][0]["text"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        text.contains("Folder: 2014/Lisbon trip. Taken: 2014-07."),
        "{text}"
    );
}

#[tokio::test]
async fn tag_endpoint_returns_bad_gateway_when_upstream_fails() {
    let gateway_url = spawn_failing_gateway().await;
    let server_url = spawn_phototag_server(gateway_url).await;

    let client = reqwest::Client::new();
    let response = client
        .post(format!("{server_url}/tag"))
        .header("content-type", "image/jpeg")
        .body(tiny_jpeg())
        .send()
        .await
        .expect("POST /tag");

    assert_eq!(response.status(), 502);
}

#[tokio::test]
async fn tag_endpoint_rejects_empty_body() {
    let gateway_url = spawn_mock_gateway("dog, beach").await;
    let server_url = spawn_phototag_server(gateway_url).await;

    let client = reqwest::Client::new();
    let response = client
        .post(format!("{server_url}/tag"))
        .body(Vec::<u8>::new())
        .send()
        .await
        .expect("POST /tag");

    assert_eq!(response.status(), 400);
}

#[tokio::test]
async fn tag_endpoint_rejects_undecodable_image() {
    let gateway_url = spawn_mock_gateway("dog, beach").await;
    let server_url = spawn_phototag_server(gateway_url).await;

    let response = reqwest::Client::new()
        .post(format!("{server_url}/tag"))
        .header("content-type", "image/heic")
        .body(b"not an image we can decode".to_vec())
        .send()
        .await
        .expect("POST /tag");

    assert_eq!(response.status(), 422);
}

#[tokio::test]
async fn config_endpoint_reports_settings() {
    let gateway_url = spawn_mock_gateway("dog, beach").await;
    let server_url = spawn_phototag_server(gateway_url).await;
    let info: phototag_common::ServerInfo = reqwest::get(format!("{server_url}/config"))
        .await
        .expect("GET /config")
        .json()
        .await
        .expect("parse");
    assert_eq!(info.model, "test-model");
    assert_eq!(info.max_edge, 1280);
    assert!(info.prompt.starts_with("Look at this photo"));
}
