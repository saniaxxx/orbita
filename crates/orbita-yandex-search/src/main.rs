use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{Context, Result};
use orbita_yandex_search::yandex::YandexEngine;
use orbita_yandex_search::{AppState, Config, build_router};

#[tokio::main]
async fn main() -> Result<()> {
    orbita_core::init_tracing();

    let config = Config::from_env().map_err(anyhow::Error::msg)?;
    let engine = Arc::new(
        YandexEngine::new(config.timeout, config.lr.clone())
            .context("building the Yandex HTTP client")?,
    );
    let state = Arc::new(AppState::new(&config, engine));
    let app = build_router(state);

    let addr: SocketAddr = format!("{}:{}", config.host, config.port)
        .parse()
        .with_context(|| format!("invalid listen address {}:{}", config.host, config.port))?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr}"))?;
    tracing::info!(
        %addr,
        timeout_secs = config.timeout.as_secs_f64(),
        max_results = config.max_results,
        cache_ttl_secs = config.cache_ttl.as_secs(),
        rate_limit_per_min = config.rate_limit_per_min,
        lr = config.lr.as_deref().unwrap_or(""),
        "yandex-search listening"
    );

    axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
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
