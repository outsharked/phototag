mod helpers;

use helpers::{spawn_failing_gateway, spawn_mock_gateway, spawn_recording_gateway};
use phototag_common::TagContext;
use phototag_server::config::ServerConfig;
use phototag_server::llm_client::GatewayClient;

fn test_config(gateway_url: String) -> ServerConfig {
    ServerConfig {
        listen_addr: "127.0.0.1:0".into(),
        gateway_url,
        gateway_model: "test-model".into(),
        gateway_timeout_secs: 5,
        max_edge: 1280,
        prompt: None,
        whisper_url: None,
        whisper_timeout_secs: 5,
    }
}

#[tokio::test]
async fn extracts_keywords_from_comma_separated_response() {
    let base_url = spawn_mock_gateway("dog, beach, sunset").await;
    let client = GatewayClient::new(&test_config(base_url));

    let keywords = client
        .tag(b"fake-image-bytes", "image/jpeg", &TagContext::default())
        .await
        .expect("tag")
        .keywords;

    assert_eq!(keywords, vec!["dog", "beach", "sunset"]);
}

#[tokio::test]
async fn extracts_keywords_from_json_array_response() {
    let base_url = spawn_mock_gateway(r#"["dog", "beach", "sunset"]"#).await;
    let client = GatewayClient::new(&test_config(base_url));

    let keywords = client
        .tag(b"fake-image-bytes", "image/jpeg", &TagContext::default())
        .await
        .expect("tag")
        .keywords;

    assert_eq!(keywords, vec!["dog", "beach", "sunset"]);
}

#[tokio::test]
async fn errors_when_gateway_request_fails() {
    let base_url = spawn_failing_gateway().await;
    let client = GatewayClient::new(&test_config(base_url));

    let result = client
        .tag(b"fake-image-bytes", "image/jpeg", &TagContext::default())
        .await;

    assert!(result.is_err());
}

#[tokio::test]
async fn errors_on_apology_refusal_response() {
    let base_url =
        spawn_mock_gateway("I'm sorry, but I cannot help with that request as it violates policy.")
            .await;
    let client = GatewayClient::new(&test_config(base_url));

    let result = client
        .tag(b"fake-image-bytes", "image/jpeg", &TagContext::default())
        .await;

    assert!(
        result.is_err(),
        "a refusal response should bail rather than return a single bogus keyword"
    );
}

#[tokio::test]
async fn errors_on_unfortunately_refusal_response() {
    let base_url = spawn_mock_gateway(
        "Unfortunately, I am not able to process this image due to content policy restrictions.",
    )
    .await;
    let client = GatewayClient::new(&test_config(base_url));

    let result = client
        .tag(b"fake-image-bytes", "image/jpeg", &TagContext::default())
        .await;

    assert!(
        result.is_err(),
        "a refusal response should bail rather than return a single bogus keyword"
    );
}

#[tokio::test]
async fn reads_a_json_reply_with_caption_and_cleans_the_keywords() {
    let base_url = spawn_mock_gateway(
        r#"{"caption": "A band plays\n on a stage.", "keywords": ["Concert", "live music", "guitars", "outdoor", "crowd"]}"#,
    )
    .await;
    let client = GatewayClient::new(&test_config(base_url));

    let tagged = client
        .tag(b"fake-image-bytes", "image/jpeg", &TagContext::default())
        .await
        .expect("tag");

    assert_eq!(tagged.keywords, vec!["concert", "guitar", "crowd"]);
    assert_eq!(tagged.caption.as_deref(), Some("A band plays on a stage."));
    assert!(
        tagged.raw.unwrap().contains("live music"),
        "the raw reply is kept as received"
    );
}

#[tokio::test]
async fn asks_for_deterministic_json_with_the_files_context() {
    let (base_url, seen) =
        spawn_recording_gateway(r#"{"caption": "x", "keywords": ["dog", "beach"]}"#).await;
    let client = GatewayClient::new(&test_config(base_url));
    let ctx = TagContext {
        folder: Some("2014/Lisbon".into()),
        taken: Some("2014-07".into()),
    };

    client
        .tag(b"fake-image-bytes", "image/jpeg", &ctx)
        .await
        .expect("tag");

    let req = seen.lock().unwrap().clone().expect("a request");
    assert_eq!(req["temperature"], 0.0);
    assert_eq!(req["response_format"]["type"], "json_schema");
    assert_eq!(
        req["response_format"]["json_schema"]["schema"]["required"][1],
        "keywords"
    );
    let text = req["messages"][0]["content"][0]["text"].as_str().unwrap();
    assert!(
        text.contains("Folder: 2014/Lisbon. Taken: 2014-07."),
        "{text}"
    );
}

#[tokio::test]
async fn errors_when_nothing_usable_is_left_after_clean_up() {
    let base_url =
        spawn_mock_gateway(r#"{"caption": "x", "keywords": ["outdoor", "red shirt"]}"#).await;
    let client = GatewayClient::new(&test_config(base_url));

    let result = client
        .tag(b"fake-image-bytes", "image/jpeg", &TagContext::default())
        .await;

    assert!(result.is_err());
}
