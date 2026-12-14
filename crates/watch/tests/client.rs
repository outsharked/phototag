mod helpers;

use helpers::{spawn_captioning_phototag_server, spawn_mock_phototag_server};
use phototag_common::TagContext;
use phototag_watch::client::TaggerClient;

fn make_test_jpeg(dir: &tempfile::TempDir, name: &str) -> std::path::PathBuf {
    let path = dir.path().join(name);
    let img = image::RgbImage::new(4, 4);
    img.save(&path).expect("save test jpeg");
    path
}

#[tokio::test]
async fn tag_image_returns_keywords_from_server() {
    let server_url = spawn_mock_phototag_server(&["dog", "beach"]).await;
    let dir = tempfile::TempDir::new().unwrap();
    let path = make_test_jpeg(&dir, "photo.jpg");

    let client = TaggerClient::new(server_url);
    let tagged = client
        .tag_image(&path, &TagContext::default())
        .await
        .unwrap();

    assert_eq!(
        tagged.keywords,
        vec!["dog".to_string(), "beach".to_string()]
    );
    assert_eq!(tagged.caption, None, "an older server sends no caption");
}

#[tokio::test]
async fn tag_image_sends_context_and_returns_the_caption() {
    let (server_url, seen) = spawn_captioning_phototag_server(&["dog"], "A dog.").await;
    let dir = tempfile::TempDir::new().unwrap();
    let path = make_test_jpeg(&dir, "photo.jpg");
    let ctx = TagContext {
        folder: Some("2014/Lisbon trip".into()),
        taken: Some("2014-07".into()),
    };

    let tagged = TaggerClient::new(server_url)
        .tag_image(&path, &ctx)
        .await
        .unwrap();

    assert_eq!(tagged.caption.as_deref(), Some("A dog."));
    assert_eq!(
        seen.lock().unwrap()[0],
        "folder=2014%2FLisbon+trip&taken=2014-07"
    );
}
