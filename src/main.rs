mod config;
mod http;
mod hue;
mod server;

use std::sync::Arc;

use anyhow::Context;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use tracing_subscriber::EnvFilter;

use crate::{
    config::Config,
    http::{HttpConfig, MCP_PATH, TlsListener},
    server::HueServer,
};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Loaded before logging is set up, so that `.env` can also set `RUST_LOG`.
    let dotenv_warning = config::load_dotenv();

    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    if let Some(warning) = dotenv_warning {
        tracing::warn!("{warning}");
    }

    let http = HttpConfig::from_env()?;

    let config = Config::from_env();
    tracing::info!(
        bridge_host = config
            .bridge_host
            .as_deref()
            .unwrap_or("<discovered via mDNS>"),
        app_key_configured = config.app_key.is_some(),
        bridge_id_pinned = config.bridge_id.is_some(),
        "Hue bridge configuration loaded"
    );
    let hue_server = HueServer::new(&config).context("cannot set up the Hue bridge client")?;

    let service: StreamableHttpService<HueServer, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(hue_server.clone()),
        Default::default(),
        StreamableHttpServerConfig::default().with_allowed_hosts(http.allowed_hosts()),
    );
    let router = http::protect(
        axum::Router::new().nest_service(MCP_PATH, service),
        http.token.clone(),
    );

    // Loaded before listening, so that a bad certificate stops the start.
    let tls = http
        .tls
        .as_ref()
        .map(http::server_config)
        .transpose()
        .context("cannot set up TLS")?;

    let listener = tokio::net::TcpListener::bind(http.bind)
        .await
        .with_context(|| format!("cannot listen on {}", http.bind))?;
    tracing::info!(
        token_required = http.token.is_some(),
        allowed_hosts = ?http.allowed_hosts(),
        "hue-mcp listening on {}://{}{MCP_PATH}",
        http.scheme(),
        http.bind
    );
    if http.token.is_none() {
        tracing::warn!(
            "{} is not set: any program on this machine can use the server",
            http::TOKEN_ENV
        );
    }

    let served = match tls {
        Some(tls) => {
            let listener = TlsListener::new(listener, Arc::new(tls))?;
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown())
                .await
        }
        None => {
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown())
                .await
        }
    };
    served.context("HTTP server error")
}

async fn shutdown() {
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutting down");
}
