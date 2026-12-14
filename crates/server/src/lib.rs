pub mod cleanup;
pub mod config;
pub mod llm_client;
pub mod resize;
pub mod tag;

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
}

pub async fn create_app_state(config: ServerConfig) -> Result<AppState> {
    Ok(AppState {
        gateway: GatewayClient::new(&config),
        max_edge: config.max_edge,
    })
}

pub fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/tag", post(tag::tag_handler))
        .route("/config", get(config_handler))
        // Default axum body limit (2MB) is too small for real photos.
        .layer(DefaultBodyLimit::max(25 * 1024 * 1024))
        .with_state(state)
}

/// `GET /config`: the model, image size and prompt in use (no secrets).
async fn config_handler(State(state): State<AppState>) -> Json<ServerInfo> {
    Json(ServerInfo {
        model: state.gateway.model().to_string(),
        max_edge: state.max_edge,
        prompt: state.gateway.prompt().to_string(),
    })
}
