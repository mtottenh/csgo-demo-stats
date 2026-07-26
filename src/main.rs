use portal_demo_stats::config::Config;
use portal_demo_stats::http::{router, AppState};
use portal_demo_stats::scanner::{self, ScannerStatus, SharedStatus};
use std::sync::{Arc, Mutex};
use tracing::info;
use tracing_subscriber::EnvFilter;

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("portal_demo_stats=info,info")),
        )
        .init();

    portal_demo_stats::telemetry::install_from_env();

    let config = Config::from_env();
    info!(
        "starting portal-demo-stats: port={} data_dir={} interval={}s s3={}",
        config.port,
        config.data_dir.display(),
        config.scan_interval_secs,
        config
            .s3
            .as_ref()
            .map(|s| s.bucket.as_str())
            .unwrap_or("disabled")
    );

    let status = Arc::new(SharedStatus(Mutex::new(ScannerStatus::default())));

    let state = AppState {
        stats_dir: config.stats_dir(),
        status: Arc::clone(&status),
    };

    tokio::spawn(scanner::run(config.clone(), Arc::clone(&status)));

    let addr = std::net::SocketAddr::from(([0, 0, 0, 0], config.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .unwrap_or_else(|e| panic!("failed to bind {addr}: {e}"));
    info!("listening on http://{addr}");
    axum::serve(listener, router(state))
        .await
        .expect("server error");
}
