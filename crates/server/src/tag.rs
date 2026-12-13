use axum::{
    body::Bytes,
    extract::State,
    http::{header::CONTENT_TYPE, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use phototag_common::TagResponse;
use serde::Serialize;

use crate::AppState;

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

pub async fn tag_handler(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if body.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: "empty request body".into(),
            }),
        )
            .into_response();
    }

    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("image/jpeg")
        .to_string();

    let max_edge = state.max_edge;
    let prepared = match tokio::task::spawn_blocking(move || {
        crate::resize::prepare(&body, &content_type, max_edge)
    })
    .await
    {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => {
            tracing::warn!("could not prepare image: {e:#}");
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                Json(ErrorBody {
                    error: format!("could not prepare image: {e:#}"),
                }),
            )
                .into_response();
        }
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorBody {
                    error: format!("resize task failed: {e}"),
                }),
            )
                .into_response();
        }
    };

    match state
        .gateway
        .extract_keywords(&prepared.bytes, &prepared.content_type)
        .await
    {
        Ok(keywords) => (StatusCode::OK, Json(TagResponse { keywords })).into_response(),
        Err(e) => {
            tracing::warn!("tag request failed: {e:#}");
            (
                StatusCode::BAD_GATEWAY,
                Json(ErrorBody {
                    error: e.to_string(),
                }),
            )
                .into_response()
        }
    }
}
