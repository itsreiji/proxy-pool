//! Read-only snapshots of live connections and the redacted log buffer.

use axum::{Json, Router, extract::State, http::header, response::IntoResponse, routing::get};
use proxy_pool_core::{
    api::{ConnectionSummary, LogEntrySummary},
    observability::LogLevel,
};
use serde::Deserialize;

use crate::{ApiError, AppState, extract::ApiQuery};

pub fn router() -> Router<AppState> {
    Router::new()
        .route("/api/connections", get(connections))
        .route("/api/logs", get(logs))
        .route("/api/logs/download", get(download))
}

async fn connections(State(state): State<AppState>) -> Json<Vec<ConnectionSummary>> {
    Json(state.shared.connections.snapshot())
}

#[derive(Deserialize)]
struct LogQuery {
    level: Option<String>,
    limit: Option<u64>,
}

fn min_level(query: &LogQuery) -> Result<Option<LogLevel>, ApiError> {
    query
        .level
        .as_deref()
        .map(|level| {
            LogLevel::parse(level).ok_or_else(|| {
                ApiError::bad_request("level must be trace, debug, info, warn or error")
            })
        })
        .transpose()
}

async fn logs(
    State(state): State<AppState>,
    ApiQuery(query): ApiQuery<LogQuery>,
) -> Result<Json<Vec<LogEntrySummary>>, ApiError> {
    let level = min_level(&query)?;
    let limit = query.limit.unwrap_or(200).clamp(1, 1000) as usize;
    Ok(Json(
        state
            .shared
            .logs
            .snapshot(level, limit)
            .into_iter()
            .map(|entry| LogEntrySummary {
                timestamp_ms: entry.timestamp_ms,
                level: entry.level.as_str().into(),
                target: entry.target,
                message: entry.message,
            })
            .collect(),
    ))
}

async fn download(
    State(state): State<AppState>,
    ApiQuery(query): ApiQuery<LogQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let level = min_level(&query)?;
    Ok((
        [
            (header::CONTENT_TYPE, "text/plain; charset=utf-8"),
            (
                header::CONTENT_DISPOSITION,
                "attachment; filename=\"logs.txt\"",
            ),
        ],
        state.shared.logs.render_text(level),
    ))
}
