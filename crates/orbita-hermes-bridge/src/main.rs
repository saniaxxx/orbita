use std::sync::Arc;

use anyhow::{Context, Result};
use orbita_hermes_bridge::{AppState, Config, Gateway, ProcessAttacher, build_router};
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<()> {
    orbita_core::init_tracing();

    let config = Arc::new(Config::from_env().map_err(anyhow::Error::msg)?);
    let attacher = Arc::new(ProcessAttacher::new(config.clone()));
    let gateway = Arc::new(Gateway::new(config.clone(), attacher));
    let app = build_router(AppState::new(gateway));

    let addr = format!("{}:{}", config.host, config.port);
    let listener = TcpListener::bind(&addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    tracing::info!(
        %addr,
        hermes_bin = %config.hermes_bin,
        hermes_home = %config.hermes_home,
        "hermes voice bridge listening"
    );

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serving HTTP")?;
    Ok(())
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .expect("installing a SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
    }

    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }

    tracing::info!("shutting down");
}
