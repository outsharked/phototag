pub mod cleanup;
pub mod config;
pub mod faces;
pub mod llm_client;
pub mod music;
pub mod resize;
pub mod tag;
pub mod transcribe;
use anyhow::Result;
use axum::{
    extract::{DefaultBodyLimit, State},
    routing::{get, post},
    Json, Router,
};
use phototag_common::ServerInfo;

use config::ServerConfig;
use llm_client::GatewayClient;

#[derive(Clone)]
pub struct AppState {
    pub gateway: GatewayClient,
    /// See `ServerConfig::max_edge`.
    pub max_edge: u32,
    /// Set when `PHOTOTAG_WHISPER_URL` is.
    pub whisper: Option<transcribe::WhisperClient>,
}

pub async fn create_app_state(config: ServerConfig) -> Result<AppState> {
    Ok(AppState {
        gateway: GatewayClient::new(&config),
        max_edge: config.max_edge,
        whisper: config.whisper_url.as_deref().map(|u| {
            transcribe::WhisperClient::new(
                u,
                std::time::Duration::from_secs(config.whisper_timeout_secs),
            )
        }),
    })
}

/// Largest photo accepted.
pub const MAX_IMAGE_BYTES: usize = 25 * 1024 * 1024;

/// Largest audio accepted: 2 hours of 16 kHz mono 16-bit WAV is 230 MB.
pub const MAX_AUDIO_BYTES: usize = 240 * 1024 * 1024;

pub fn build_router(state: AppState) -> Router {
    Router::new()
        // Default axum body limit (2MB) is too small for real photos.
        .route(
            "/tag",
            post(tag::tag_handler).layer(DefaultBodyLimit::max(MAX_IMAGE_BYTES)),
        )
        .route(
            "/transcribe",
            post(transcribe::transcribe_handler).layer(DefaultBodyLimit::max(MAX_AUDIO_BYTES)),
        )
        .route(
            "/faces",
            post(faces::faces_handler).layer(DefaultBodyLimit::max(MAX_IMAGE_BYTES)),
        )
        .route("/config", get(config_handler))
        .with_state(state)
}

/// `GET /config`: the model, image size and prompt in use (no secrets).
async fn config_handler(State(state): State<AppState>) -> Json<ServerInfo> {
    Json(ServerInfo {
        model: state.gateway.model().to_string(),
        max_edge: state.max_edge,
        prompt: state.gateway.prompt().to_string(),
        transcribe: state.whisper.is_some(),
        faces: true,
    })
}
