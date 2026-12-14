//! `POST /transcribe` against a mock whisper.cpp server.

use std::sync::{Arc, Mutex};

use axum::{body::Bytes, extract::DefaultBodyLimit, routing::post, Json, Router};
use phototag_common::{ServerInfo, TranscribeResponse};
use phototag_server::config::ServerConfig;
use phototag_server::{build_router, create_app_state};
use serde_json::json;
use tokio::net::TcpListener;

async fn serve(app: Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    format!("http://{addr}")
}

/// A whisper.cpp stand-in answering `/inference` with `reply`, keeping the last request body.
async fn mock_whisper(reply: serde_json::Value) -> (String, Arc<Mutex<Vec<u8>>>) {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_in = seen.clone();
    let app = Router::new()
        .route(
            "/inference",
            post(move |body: Bytes| {
                let reply = reply.clone();
                let seen = seen_in.clone();
                async move {
                    *seen.lock().unwrap() = body.to_vec();
                    Json(reply)
                }
            }),
        )
        .layer(DefaultBodyLimit::disable());
    (serve(app).await, seen)
}

async fn phototag_server(whisper_url: Option<String>) -> String {
    let config = ServerConfig {
        listen_addr: "127.0.0.1:0".into(),
        gateway_url: "http://127.0.0.1:9".into(),
        gateway_model: "test-model".into(),
        gateway_timeout_secs: 5,
        max_edge: 1280,
        prompt: None,
        whisper_url,
        whisper_timeout_secs: 5,
    };
    serve(build_router(create_app_state(config).await.unwrap())).await
}

/// A valid 16 kHz mono WAV of `samples` zero samples.
fn wav(samples: u32) -> Vec<u8> {
    let data = samples * 2;
    let mut v = b"RIFF".to_vec();
    v.extend_from_slice(&(36 + data).to_le_bytes());
    v.extend_from_slice(b"WAVEfmt ");
    v.extend_from_slice(&16u32.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&1u16.to_le_bytes());
    v.extend_from_slice(&16000u32.to_le_bytes());
    v.extend_from_slice(&32000u32.to_le_bytes());
    v.extend_from_slice(&2u16.to_le_bytes());
    v.extend_from_slice(&16u16.to_le_bytes());
    v.extend_from_slice(b"data");
    v.extend_from_slice(&data.to_le_bytes());
    v.resize(v.len() + data as usize, 0);
    v
}

async fn post_wav(url: &str, body: Vec<u8>) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{url}/transcribe"))
        .header("content-type", "audio/wav")
        .body(body)
        .send()
        .await
        .expect("POST /transcribe")
}

#[tokio::test]
async fn speech_comes_back_as_srt_and_the_request_asks_for_detail_in_any_language() {
    let (whisper, seen) = mock_whisper(json!({
        "detected_language": "english",
        "segments": [
            {"start": 0.3, "end": 2.0, "text": " Look at the ducks!"},
            {"start": 2.0, "end": 3.0, "text": " Thank you."}
        ]
    }))
    .await;
    let url = phototag_server(Some(whisper)).await;

    let r = post_wav(&url, wav(16000)).await;
    assert_eq!(r.status(), 200);
    let t: TranscribeResponse = r.json().await.unwrap();
    assert_eq!(
        t.srt.as_deref(),
        Some("1\n00:00:00,300 --> 00:00:02,000\nLook at the ducks!\n\n")
    );
    assert_eq!(t.text, "Look at the ducks!");
    assert_eq!(t.language.as_deref(), Some("english"));

    let body = String::from_utf8_lossy(&seen.lock().unwrap()).into_owned();
    assert!(
        body.contains("name=\"file\"; filename=\"audio.wav\""),
        "{body:.300}"
    );
    assert!(body.contains("verbose_json"));
    assert!(body.contains("name=\"language\"\r\n\r\nauto"));
}

#[tokio::test]
async fn only_filler_is_no_speech() {
    let (whisper, _) = mock_whisper(json!({
        "segments": [{"start": 0.8, "end": 3.8, "text": " Thank you."}]
    }))
    .await;
    let url = phototag_server(Some(whisper)).await;
    let t: TranscribeResponse = post_wav(&url, wav(16000)).await.json().await.unwrap();
    assert_eq!(t.srt, None);
}

#[tokio::test]
async fn unconfigured_not_wav_and_upstream_failure_are_reported() {
    let url = phototag_server(None).await;
    assert_eq!(post_wav(&url, wav(10)).await.status(), 501);
    let info: ServerInfo = reqwest::get(format!("{url}/config"))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!info.transcribe);

    let (whisper, _) = mock_whisper(json!({"segments": []})).await;
    let url = phototag_server(Some(whisper)).await;
    assert_eq!(
        post_wav(&url, b"not audio at all, honestly".repeat(3))
            .await
            .status(),
        400
    );

    let url = phototag_server(Some("http://127.0.0.1:9".into())).await;
    assert_eq!(post_wav(&url, wav(10)).await.status(), 502);
}

#[tokio::test]
async fn audio_bigger_than_the_photo_limit_is_accepted() {
    let (whisper, seen) = mock_whisper(json!({"segments": []})).await;
    let url = phototag_server(Some(whisper)).await;
    // 30 MB: over /tag's 25 MB limit, well under the 2-hour audio limit.
    let r = post_wav(&url, wav(15 * 1024 * 1024)).await;
    assert_eq!(r.status(), 200);
    assert!(seen.lock().unwrap().len() > 30 * 1024 * 1024);
}

#[tokio::test]
async fn music_is_skipped_only_when_asked() {
    let (whisper, seen) = mock_whisper(serde_json::json!({
        "segments": [{"start": 0.0, "end": 1.0, "text": " Ask not."}],
    }))
    .await;
    let url = phototag_server(Some(whisper)).await;
    let post = |query: &'static str, wav: Vec<u8>| {
        let url = format!("{url}/transcribe{query}");
        async move {
            let r = reqwest::Client::new().post(url).body(wav).send().await;
            r.unwrap().json::<TranscribeResponse>().await.unwrap()
        }
    };

    let t = post("?skip_music=true", chord(8)).await;
    assert!(t.music && t.srt.is_none(), "{t:?}");
    assert!(seen.lock().unwrap().is_empty(), "whisper isn't asked");

    assert!(post("", chord(8)).await.srt.is_some());
    let speech = include_bytes!("data/jfk.wav").to_vec();
    let t = post("?skip_music=true", speech).await;
    assert!(!t.music && t.srt.is_some(), "{t:?}");
}

/// An organ-like chord that changes every half second.
fn chord(seconds: u32) -> Vec<u8> {
    let mut v = wav(seconds * 16000);
    let chords = [
        [220.0, 277.2, 329.6],
        [293.7, 370.0, 440.0],
        [329.6, 415.3, 493.9],
    ];
    for (i, s) in v[44..].as_chunks_mut().0.iter_mut().enumerate() {
        let t = i as f32 / 16000.0;
        let fade = (-4.0 * (t % 0.5)).exp();
        let x: f32 = chords[(t * 2.0) as usize % 3]
            .iter()
            .flat_map(|hz| (1..5).map(move |h| (hz * h as f32, 1.0 / h as f32)))
            .map(|(hz, a)| a * (std::f32::consts::TAU * hz * t).sin())
            .sum();
        *s = ((x * fade * 5000.0) as i16).to_le_bytes();
    }
    v
}
