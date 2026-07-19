//! HTTP API: `GET /stats/{filename}` and `GET /health`.

use crate::scanner::SharedStatus;
use axum::extract::{Path as AxumPath, State};
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone)]
pub struct AppState {
    pub stats_dir: PathBuf,
    pub status: Arc<SharedStatus>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/stats/{filename}", get(serve_stats))
        .route("/health", get(health))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .with_state(state)
}

async fn serve_stats(
    State(state): State<AppState>,
    AxumPath(filename): AxumPath<String>,
) -> Response {
    // Path traversal hardening: literal file names only.
    if filename.contains('/')
        || filename.contains('\\')
        || filename.contains("..")
        || !filename.ends_with(".dem.stats.json")
    {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    match tokio::fs::read(state.stats_dir.join(&filename)).await {
        Ok(bytes) => (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/json")],
            bytes,
        )
            .into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

async fn health(State(state): State<AppState>) -> Response {
    let (parsed, pending, failed) = {
        let st = state.status.0.lock().unwrap();
        (st.parsed, st.pending, st.failed())
    };
    Json(json!({
        "status": "ok",
        "parsed": parsed,
        "pending": pending,
        "failed": failed,
    }))
    .into_response()
}
