mod auth_bridge;
mod config;
mod error;
mod extractor;
mod handler;
mod session;
mod stream;
mod upstream;

use std::sync::Arc;
use std::sync::atomic::Ordering;

use anyhow::Result;
use axum::Router;
use axum::routing::{get, post};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;

#[tokio::main]
async fn main() -> Result<()> {
    codex_utils_rustls_provider::ensure_rustls_crypto_provider();
    let config = config::Config::load()?;
    let listener = TcpListener::bind(config.listen).await?;
    let addr = listener.local_addr()?;
    let drain = config.drain;
    let state = Arc::new(handler::App {
        upstream: upstream::Upstream::new(&config).await?,
        permits: Arc::new(Semaphore::new(config.in_flight)),
        sessions: session::Store::new(config.sessions, config.ttl),
        draining: false.into(),
        config,
    });
    let app = Router::new()
        .route(
            "/healthz",
            get(|| async { axum::Json(json!({"status":"ok"})) }),
        )
        .route("/readyz", get(handler::ready))
        .route("/v1/responses", post(handler::responses))
        .with_state(state.clone());
    let stop = Arc::new(tokio::sync::Notify::new());
    let signal = stop.clone();
    let server = axum::serve(listener, app).with_graceful_shutdown(async move {
        signal.notified().await;
    });
    let mut task = tokio::spawn(async move { server.await });
    println!("{}", json!({"listening":addr}));
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let terminate = async {
        #[cfg(unix)]
        term.recv().await;
        #[cfg(not(unix))]
        std::future::pending::<()>().await;
    };
    tokio::select! {
        result = &mut task => return Ok(result??),
        result = tokio::signal::ctrl_c() => result?,
        _ = terminate => {}
    }
    state.draining.store(true, Ordering::Release);
    stop.notify_one();
    if let Ok(result) = tokio::time::timeout(drain, &mut task).await {
        result??;
    } else {
        task.abort();
    }
    Ok(())
}
