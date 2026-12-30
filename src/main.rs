mod auth;
mod config;
mod metrics;
mod moviebox;
mod routes;

use axum::{
    routing::{any, get, post},
    Router,
};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tracing_subscriber::EnvFilter;

use crate::config::AppConfig;
use crate::metrics::NodeMetrics;
use crate::moviebox::MovieBoxService;
use crate::routes::{
    health_handler, internal_metrics_handler, internal_ping_handler, relay_mb_handler,
    relay_stream_handler, AppState,
};

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .json()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();

    let cfg = AppConfig::from_env();
    let port = cfg.port;

    let http = reqwest::Client::builder()
        .pool_max_idle_per_host(32)
        .pool_idle_timeout(Duration::from_secs(90))
        .tcp_keepalive(Duration::from_secs(60))
        .connect_timeout(Duration::from_secs(4))
        .redirect(reqwest::redirect::Policy::limited(3))
        .build()
        .expect("Failed to build reqwest HTTP client");

    let state = Arc::new(AppState {
        mb: MovieBoxService::new(http.clone(), cfg.clone()),
        metrics: NodeMetrics::new(),
        cfg,
        http,
    });

    // Background warmup of H5 visitor token so first user request is fast
    let warm_state = state.clone();
    tokio::spawn(async move {
        let _ = warm_state.mb.h5.ensure_token(false).await;
    });

    let app = Router::new()
        .route("/health", get(health_handler))
        .route("/internal/metrics", get(internal_metrics_handler))
        .route("/relay/internal/ping", get(internal_ping_handler))
        .route("/relay/stream", post(relay_stream_handler))
        .route("/relay/mb/*tail", any(relay_mb_handler))
        .with_state(state.clone());

    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!(
        event = "server_start",
        node_id = %state.cfg.node_id,
        region = %state.cfg.region_tag,
        port = port,
        version = %state.cfg.version,
        "ProphecyVerse Rust MovieBox node listening"
    );

    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .expect("Failed to bind TCP listener");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("Axum server exited with error");

    tracing::info!(event = "server_shutdown", "Graceful shutdown complete");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            sig.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }
    tracing::info!(event = "shutdown_signal_received", "Draining active requests");
}
