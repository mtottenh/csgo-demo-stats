//! HTTP API: `GET /stats/{filename}` and `GET /health`.

use crate::scanner::SharedStatus;
use axum::extract::{MatchedPath, Path as AxumPath, Request, State};
use axum::http::{header, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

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
        .layer(axum::middleware::from_fn(track_http))
        .with_state(state)
}

/// RED metrics per route. The label is the route TEMPLATE
/// (`/stats/{filename}`), never the resolved path — file names are
/// unbounded and would blow the cardinality budget.
async fn track_http(req: Request, next: Next) -> Response {
    let route = req
        .extensions()
        .get::<MatchedPath>()
        .map(|p| p.as_str().to_owned())
        .unwrap_or_else(|| "unmatched".to_owned());
    let method = req.method().as_str().to_owned();
    let start = Instant::now();

    let resp = next.run(req).await;

    let labels = [
        ("route", route),
        ("method", method),
        ("status", resp.status().as_u16().to_string()),
    ];
    metrics::counter!("portal_demo_stats_http_requests_total", &labels).increment(1);
    metrics::histogram!(
        "portal_demo_stats_http_request_duration_seconds",
        &labels[..2]
    )
    .record(start.elapsed().as_secs_f64());
    resp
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
    let (parsed, pending, failed, quality) = {
        let st = state.status.0.lock().unwrap();
        (st.parsed, st.pending, st.failed(), st.quality_counts())
    };
    Json(json!({
        "status": "ok",
        "parsed": parsed,
        "pending": pending,
        // Includes demos whose parse was rejected by the quality checks.
        "failed": failed,
        // Published stats files by quality status (`unchecked` = written
        // before quality checks existed) and `rejected` parses.
        "quality": quality,
    }))
    .into_response()
}
