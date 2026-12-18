//! `POST /faces` with the real models, on a public-domain photo of three people. What OpenCV's own
//! `FaceDetectorYN` and `FaceRecognizerSF` make of it is in `data/three-faces.opencv.json`.

use std::io::Cursor;

use image::{DynamicImage, ImageFormat};
use phototag_common::{FacesResponse, FoundFace, ServerInfo};
use phototag_server::config::ServerConfig;
use phototag_server::{build_router, create_app_state};
use serde::Deserialize;
use tokio::net::TcpListener;

const PHOTO: &[u8] = include_bytes!("data/three-faces.jpg");

#[derive(Deserialize)]
struct Reference {
    width: u32,
    height: u32,
    faces: Vec<ReferenceFace>,
}

#[derive(Deserialize)]
struct ReferenceFace {
    /// x, y, width, height in pixels.
    r#box: [f32; 4],
    score: f32,
    embedding: Vec<f32>,
}

async fn server() -> String {
    let config = ServerConfig {
        listen_addr: "127.0.0.1:0".into(),
        gateway_url: "http://127.0.0.1:9".into(),
        gateway_model: "test-model".into(),
        gateway_timeout_secs: 5,
        max_edge: 1280,
        prompt: None,
        whisper_url: None,
        whisper_timeout_secs: 5,
    };
    let app = build_router(create_app_state(config).await.unwrap());
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("local_addr");
    tokio::spawn(async move { axum::serve(listener, app).await.expect("serve") });
    format!("http://{addr}")
}

async fn post(url: &str, body: Vec<u8>) -> reqwest::Response {
    reqwest::Client::new()
        .post(format!("{url}/faces"))
        .body(body)
        .send()
        .await
        .expect("POST /faces")
}

async fn faces(body: Vec<u8>) -> FacesResponse {
    let res = post(&server().await, body).await;
    let (status, text) = (res.status(), res.text().await.unwrap());
    assert_eq!(status, 200, "{text}");
    serde_json::from_str(&text).unwrap()
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    assert_eq!((a.len(), b.len()), (128, 128));
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn png(img: &DynamicImage) -> Vec<u8> {
    let mut out = Cursor::new(Vec::new());
    img.write_to(&mut out, ImageFormat::Png).unwrap();
    out.into_inner()
}

/// The face whose middle is nearest `x` (0 to 1).
fn at(found: &FacesResponse, x: f32) -> &FoundFace {
    let off = |f: &FoundFace| (f.x + f.w / 2.0 - x).abs();
    found
        .faces
        .iter()
        .min_by(|a, b| off(a).total_cmp(&off(b)))
        .unwrap()
}

#[tokio::test]
async fn agrees_with_opencv() {
    let want: Reference =
        serde_json::from_slice(include_bytes!("data/three-faces.opencv.json")).unwrap();
    let got = faces(PHOTO.to_vec()).await;
    assert_eq!((got.width, got.height), (want.width, want.height));
    assert_eq!(got.faces.len(), want.faces.len());
    let (w, h) = (want.width as f32, want.height as f32);
    for want in &want.faces {
        let got = at(&got, (want.r#box[0] + want.r#box[2] / 2.0) / w);
        let pixels = [got.x * w, got.y * h, got.w * w, got.h * h];
        for (got, want) in pixels.into_iter().zip(want.r#box) {
            assert!((got - want).abs() < 2.0, "box {got} != {want}");
        }
        assert!((got.score - want.score).abs() < 0.02);
        let same = cosine(&got.embedding, &want.embedding);
        assert!(same > 0.98, "embedding differs from OpenCV's: {same}");
    }
}

#[tokio::test]
async fn a_person_resembles_themselves_mirrored_and_nobody_else() {
    let mirrored = image::load_from_memory(PHOTO).unwrap().fliph();
    let (a, b) = (faces(PHOTO.to_vec()).await, faces(png(&mirrored)).await);
    assert_eq!((a.faces.len(), b.faces.len()), (3, 3));
    for (i, face) in a.faces.iter().enumerate() {
        let own = at(&b, 1.0 - (face.x + face.w / 2.0));
        assert!(cosine(&face.embedding, &own.embedding) > 0.7);
        for other in a.faces.iter().skip(i + 1) {
            assert!(cosine(&face.embedding, &other.embedding) < 0.363);
        }
    }
}

#[tokio::test]
async fn a_large_photo_gives_the_same_faces() {
    let large = image::load_from_memory(PHOTO).unwrap().resize(
        3200,
        3200,
        image::imageops::FilterType::Triangle,
    );
    let (a, b) = (faces(PHOTO.to_vec()).await, faces(png(&large)).await);
    assert_eq!(b.width, 3200);
    assert_eq!(b.faces.len(), 3);
    for face in &a.faces {
        let same = at(&b, face.x + face.w / 2.0);
        assert!((same.x - face.x).abs() < 0.01 && (same.y - face.y).abs() < 0.01);
        assert!(cosine(&face.embedding, &same.embedding) > 0.9);
    }
}

#[tokio::test]
async fn a_photo_stored_sideways_is_turned_upright_first() {
    // Stored turned left, with an EXIF block saying "turn right to view" (orientation 6).
    let sideways = image::load_from_memory(PHOTO).unwrap().rotate270();
    let mut jpeg = Cursor::new(Vec::new());
    sideways.write_to(&mut jpeg, ImageFormat::Jpeg).unwrap();
    let mut exif = b"\xff\xe1\x00\x22Exif\0\0MM\0\x2a\0\0\0\x08\0\x01".to_vec();
    exif.extend_from_slice(b"\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0");
    let mut body = jpeg.into_inner();
    body.splice(2..2, exif);

    let (a, b) = (faces(PHOTO.to_vec()).await, faces(body).await);
    assert_eq!((b.width, b.height), (a.width, a.height));
    assert_eq!(b.faces.len(), 3);
    for face in &a.faces {
        assert!((at(&b, face.x + face.w / 2.0).y - face.y).abs() < 0.01);
    }
}

#[tokio::test]
async fn a_photo_without_people_has_no_faces() {
    let found = faces(png(&DynamicImage::new_rgb8(50, 2000))).await;
    assert!(found.faces.is_empty());
}

#[tokio::test]
async fn bad_bodies_are_refused() {
    let url = server().await;
    assert_eq!(post(&url, Vec::new()).await.status(), 400);
    assert_eq!(post(&url, b"not an image".to_vec()).await.status(), 422);
}

#[tokio::test]
async fn config_says_faces_are_supported() {
    let info: ServerInfo = reqwest::get(format!("{}/config", server().await))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(info.faces);
}
