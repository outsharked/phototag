use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{header::CONTENT_TYPE, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use phototag_common::TagContext;
use serde::Serialize;

use crate::AppState;

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

/// Keeps only plausible context: a folder of reasonable length without control characters,
/// and a date shaped `YYYY` or `YYYY-MM`. Anything else is dropped rather than refused: the
/// context only helps, and a photo is still worth tagging without it.
fn sane_context(ctx: TagContext) -> TagContext {
    let folder = ctx
        .folder
        .map(|f| f.trim().to_string())
        .filter(|f| !f.is_empty() && f.chars().count() <= 300 && !f.chars().any(char::is_control));
    let taken = ctx.taken.filter(|t| {
        let b = t.as_bytes();
        (b.len() == 4 || (b.len() == 7 && b[4] == b'-'))
            && b.iter()
                .enumerate()
                .all(|(i, c)| i == 4 || c.is_ascii_digit())
    });
    TagContext { folder, taken }
}

/// `POST /tag?folder=…&taken=YYYY-MM`: the image is the body; the query is optional context.
pub async fn tag_handler(
    State(state): State<AppState>,
    Query(ctx): Query<TagContext>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let ctx = sane_context(ctx);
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
        .tag(&prepared.bytes, &prepared.content_type, &ctx)
        .await
    {
        Ok(tagged) => (StatusCode::OK, Json(tagged)).into_response(),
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn context_keeps_plausible_values_and_drops_the_rest() {
        let ok = sane_context(TagContext {
            folder: Some(" 2014/Lisbon ".into()),
            taken: Some("2014-07".into()),
        });
        assert_eq!(ok.folder.as_deref(), Some("2014/Lisbon"));
        assert_eq!(ok.taken.as_deref(), Some("2014-07"));
        assert_eq!(
            sane_context(TagContext {
                folder: None,
                taken: Some("2014".into())
            })
            .taken
            .as_deref(),
            Some("2014")
        );
        let bad = sane_context(TagContext {
            folder: Some("a\nb".into()),
            taken: Some("July 2014".into()),
        });
        assert_eq!(bad, TagContext::default());
    }
}
