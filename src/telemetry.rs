//! Loopback Prometheus exporter (deploy docs: observability-design.md §4.3).
//!
//! Enabled by `METRICS_ADDR` (e.g. `127.0.0.1:9466`); unset or empty means
//! no listener and every `metrics::` call is a no-op. The listener must
//! never sit on the public service port or go through Caddy.

use metrics_exporter_prometheus::{Matcher, PrometheusBuilder};
use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};
use tracing::info;

/// Coarse buckets for demo parsing (1s…600s) — the design's §3 convention
/// for the parse pipeline; default web buckets would waste all resolution
/// under one second.
const PARSE_DURATION_BUCKETS: &[f64] = &[1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0, 600.0];

/// Demo file sizes on disk, 1 MiB … 1 GiB.
const PARSE_BYTES_BUCKETS: &[f64] = &[
    1_048_576.0,
    8_388_608.0,
    33_554_432.0,
    67_108_864.0,
    134_217_728.0,
    268_435_456.0,
    536_870_912.0,
    1_073_741_824.0,
];

/// Default web buckets for the HTTP RED histogram.
const HTTP_DURATION_BUCKETS: &[f64] = &[
    0.005, 0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0,
];

/// Install the Prometheus recorder + loopback HTTP listener when
/// `METRICS_ADDR` is set. Returns whether metrics are enabled.
///
/// # Panics
/// Panics on an unparseable address or a failed bind — a misconfigured
/// exporter should fail loudly at startup, not silently monitor nothing.
pub fn install_from_env() -> bool {
    let Some(addr) = std::env::var("METRICS_ADDR")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        info!("METRICS_ADDR not set — metrics exporter disabled");
        return false;
    };
    let addr: SocketAddr = addr
        .parse()
        .unwrap_or_else(|e| panic!("invalid METRICS_ADDR {addr:?}: {e}"));

    PrometheusBuilder::new()
        .with_http_listener(addr)
        .set_buckets_for_metric(
            Matcher::Full("portal_demo_stats_parse_duration_seconds".into()),
            PARSE_DURATION_BUCKETS,
        )
        .expect("bucket config")
        .set_buckets_for_metric(
            Matcher::Full("portal_demo_stats_parse_bytes".into()),
            PARSE_BYTES_BUCKETS,
        )
        .expect("bucket config")
        .set_buckets_for_metric(
            Matcher::Full("portal_demo_stats_http_request_duration_seconds".into()),
            HTTP_DURATION_BUCKETS,
        )
        .expect("bucket config")
        .install()
        .unwrap_or_else(|e| panic!("failed to start metrics exporter on {addr}: {e}"));

    metrics::gauge!("portal_demo_stats_build_info", "version" => env!("CARGO_PKG_VERSION"))
        .set(1.0);
    info!("metrics exporter listening on http://{addr}/metrics");
    true
}

/// Current Unix time in seconds, for `*_last_success_timestamp_seconds`.
pub fn unix_now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}
