mod config;
mod http;
mod hue;
mod server;

use anyhow::Context;
use rmcp::transport::streamable_http_server::{
    StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
};
use tokio_util::sync::CancellationToken;
use tracing_subscriber::EnvFilter;

use crate::{
    config::Config,
    http::{Certificates, HttpConfig, MCP_PATH, Tls, TlsListener},
    server::HueServer,
};

const USAGE: &str = "usage: hue-mcp [--version]\n\n\
    hue-mcp is configured through environment variables, or a .env file in the \
    working directory: see the README.";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => {}
        ["--version" | "-V"] => {
            println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        ["--help" | "-h"] => {
            println!("{USAGE}");
            return Ok(());
        }
        _ => anyhow::bail!("unexpected arguments {args:?}\n\n{USAGE}"),
    }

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

    let stopping = CancellationToken::new();
    let service: StreamableHttpService<HueServer, LocalSessionManager> = StreamableHttpService::new(
        move || Ok(hue_server.clone()),
        Default::default(),
        StreamableHttpServerConfig::default()
            .with_allowed_hosts(http.allowed_hosts())
            // Ends the open MCP streams at shutdown, which axum would wait for.
            .with_cancellation_token(stopping.clone()),
    );
    let router = http::protect(
        axum::Router::new().nest_service(MCP_PATH, service),
        http.token.clone(),
    );

    // Set up before listening, so that a bad certificate stops the start.
    let certificates = match &http.tls {
        None => None,
        Some(Tls::Files(files)) => {
            Some(Certificates::from_files(files).context("cannot set up TLS")?)
        }
        Some(Tls::Acme(acme)) => {
            tracing::info!(
                domains = %acme.domains.join(", "),
                staging = acme.staging,
                "getting the certificate from Let's Encrypt"
            );
            Some(http::acme_certificates(acme).context("cannot set up ACME")?)
        }
    };

    let listener = tokio::net::TcpListener::bind(http.bind)
        .await
        .with_context(|| format!("cannot listen on {}", http.bind))?;
    tracing::info!(
        token_required = http.token.is_some(),
        clients_restricted = http.allowed_clients.is_some(),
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

    let served = match certificates {
        Some(certificates) => {
            let listener = TlsListener::new(listener, certificates, http.allowed_clients.clone())?;
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown(stopping.clone()))
                .await
        }
        None => {
            axum::serve(listener, router)
                .with_graceful_shutdown(shutdown(stopping.clone()))
                .await
        }
    };
    served.context("HTTP server error")
}

/// Resolves on Ctrl-C or SIGTERM (how systemd stops a service), after closing the
/// MCP sessions through `stopping`.
async fn shutdown(stopping: CancellationToken) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(err) => {
                tracing::warn!("cannot watch for SIGTERM ({err}): only Ctrl-C stops the server");
                let _ = tokio::signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = tokio::signal::ctrl_c().await;
    tracing::info!("shutting down");
    stopping.cancel();
}
