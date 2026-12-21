//! TLS for the MCP server: certificate loading and a TLS listener for axum.

use std::{io, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use rustls::{
    ServerConfig,
    crypto::ring,
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
};
use tokio::io::AsyncWriteExt;
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{Semaphore, mpsc},
};
use tokio_rustls::{LazyConfigAcceptor, server::TlsStream};

use super::{AllowedClients, TlsFiles};

/// A client that has not finished its handshake by then is dropped.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Handshakes in progress at once: bounds what idle connections can hold.
const MAX_PENDING_HANDSHAKES: usize = 64;

#[derive(Debug, thiserror::Error)]
pub enum TlsError {
    #[error("cannot read the certificate file {path}: {reason}")]
    Certificate { path: PathBuf, reason: String },
    #[error("cannot read the private key file {path}: {reason}")]
    Key { path: PathBuf, reason: String },
    #[error("the certificate and key cannot be used: {0}")]
    Unusable(rustls::Error),
}

/// What went wrong with a PEM file, without quoting it: parse errors can
/// carry a line of the file, and the key file is secret.
fn describe(err: &rustls::pki_types::pem::Error) -> String {
    use rustls::pki_types::pem::Error;
    match err {
        Error::Io(io) => io.to_string(),
        Error::NoItemsFound => "no PEM item of the expected kind was found".to_owned(),
        _ => "the file is not valid PEM".to_owned(),
    }
}

/// The TLS settings used by the listener.
#[derive(Clone)]
pub struct Certificates {
    /// For client connections.
    pub main: Arc<ServerConfig>,
    /// For the TLS-ALPN-01 validation connections of Let's Encrypt, with ACME.
    pub challenge: Option<Arc<ServerConfig>>,
}

impl Certificates {
    /// The certificate chain and key in `files`.
    pub fn from_files(files: &TlsFiles) -> Result<Self, TlsError> {
        Ok(Self {
            main: Arc::new(server_config(files)?),
            challenge: None,
        })
    }
}

/// Settings shared by every server configuration: ring, and HTTP/1.1 only, since
/// axum is built for HTTP/1 and offering h2 would break clients that pick it.
pub(super) fn with_defaults(
    build: impl FnOnce(
        rustls::ConfigBuilder<ServerConfig, rustls::server::WantsServerCert>,
    ) -> Result<ServerConfig, rustls::Error>,
) -> Result<ServerConfig, TlsError> {
    let builder = ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(TlsError::Unusable)?
        .with_no_client_auth();
    let mut config = build(builder).map_err(TlsError::Unusable)?;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// The TLS settings for the certificate chain and key in `files`.
fn server_config(files: &TlsFiles) -> Result<ServerConfig, TlsError> {
    let certificate_error = |reason: String| TlsError::Certificate {
        path: files.cert.clone(),
        reason,
    };
    let certs = CertificateDer::pem_file_iter(&files.cert)
        .and_then(|certs| certs.collect::<Result<Vec<_>, _>>())
        .map_err(|err| certificate_error(describe(&err)))?;
    if certs.is_empty() {
        return Err(certificate_error("it holds no certificate".to_owned()));
    }
    let key = PrivateKeyDer::from_pem_file(&files.key).map_err(|err| TlsError::Key {
        path: files.key.clone(),
        reason: describe(&err),
    })?;

    with_defaults(|builder| builder.with_single_cert(certs, key))
}

/// Accepts TCP connections and hands axum those that complete a TLS handshake.
/// Handshakes run in their own tasks, so a slow client does not hold others up.
pub struct TlsListener {
    incoming: mpsc::Receiver<(TlsStream<TcpStream>, SocketAddr)>,
    local_addr: SocketAddr,
}

impl TlsListener {
    /// Serves `certificates` on `tcp`. With `clients`, connections from other
    /// addresses are dropped after their ClientHello, except ACME validations.
    pub fn new(
        tcp: TcpListener,
        certificates: Certificates,
        clients: Option<AllowedClients>,
    ) -> io::Result<Self> {
        let local_addr = tcp.local_addr()?;
        let clients = clients.map(Arc::new);
        let (sender, incoming) = mpsc::channel(MAX_PENDING_HANDSHAKES);
        let pending = Arc::new(Semaphore::new(MAX_PENDING_HANDSHAKES));
        tokio::spawn(async move {
            // Every wait also watches for the listener being dropped, so that the
            // socket is released at shutdown rather than at the next connection.
            loop {
                let permit = tokio::select! {
                    _ = sender.closed() => return,
                    permit = pending.clone().acquire_owned() => match permit {
                        Ok(permit) => permit,
                        Err(_) => return,
                    },
                };
                let accepted = tokio::select! {
                    _ = sender.closed() => return,
                    accepted = tcp.accept() => accepted,
                };
                let (stream, peer) = match accepted {
                    Ok(accepted) => accepted,
                    Err(err) => {
                        // Typically out of file descriptors: back off, then retry.
                        tracing::warn!("cannot accept a connection: {err}");
                        tokio::select! {
                            _ = sender.closed() => return,
                            _ = tokio::time::sleep(Duration::from_millis(100)) => continue,
                        }
                    }
                };
                let (certificates, clients, sender) =
                    (certificates.clone(), clients.clone(), sender.clone());
                tokio::spawn(async move {
                    // The permit is held until axum takes the connection, so that
                    // it also bounds connections waiting to be handed over.
                    let _permit = permit;
                    let handshake = tokio::time::timeout(
                        HANDSHAKE_TIMEOUT,
                        handshake(stream, peer, &certificates, clients.as_deref()),
                    )
                    .await;
                    match handshake {
                        Ok(Ok(Some(stream))) => {
                            let _ = sender.send((stream, peer)).await;
                        }
                        Ok(Ok(None)) => {}
                        Ok(Err(err)) => tracing::debug!(%peer, "TLS handshake failed: {err}"),
                        Err(_) => tracing::debug!(%peer, "TLS handshake timed out"),
                    }
                });
            }
        });
        Ok(Self {
            incoming,
            local_addr,
        })
    }
}

/// Runs the handshake of `stream`; `None` when the connection is not for axum.
async fn handshake(
    stream: TcpStream,
    peer: SocketAddr,
    certificates: &Certificates,
    clients: Option<&AllowedClients>,
) -> io::Result<Option<TlsStream<TcpStream>>> {
    let start = LazyConfigAcceptor::new(rustls::server::Acceptor::default(), stream).await?;
    if let Some(challenge) = &certificates.challenge
        && rustls_acme::is_tls_alpn_challenge(&start.client_hello())
    {
        // Checked before the client filter: Let's Encrypt does not publish the
        // addresses it validates from.
        tracing::info!(%peer, "answering a Let's Encrypt validation");
        let mut validation = start.into_stream(challenge.clone()).await?;
        let _ = validation.shutdown().await;
        return Ok(None);
    }
    if let Some(clients) = clients
        && !clients.allows(peer.ip())
    {
        tracing::debug!(%peer, "dropped a connection from an address that is not allowed");
        return Ok(None);
    }
    start.into_stream(certificates.main.clone()).await.map(Some)
}

impl axum::serve::Listener for TlsListener {
    type Io = TlsStream<TcpStream>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.incoming.recv().await {
            Some(connection) => connection,
            // The accept task only stops once this listener is dropped.
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.local_addr)
    }
}

/// Writes `contents` to a new file under the system temporary directory.
#[cfg(test)]
pub(crate) fn temp_file(name: &str, contents: &str) -> PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static COUNTER: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "hue-mcp-test-{}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, contents).unwrap();
    path
}

#[cfg(test)]
pub(crate) fn self_signed_files() -> (TlsFiles, String) {
    let generated = rcgen::generate_simple_self_signed(vec!["localhost".to_owned()]).unwrap();
    let cert_pem = generated.cert.pem();
    let files = TlsFiles {
        cert: temp_file("cert.pem", &cert_pem),
        key: temp_file("key.pem", &generated.signing_key.serialize_pem()),
    };
    (files, cert_pem)
}

#[cfg(test)]
mod tests {
    use axum::routing::get;

    use super::*;
    use crate::http::{BearerToken, MCP_PATH, protect};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn loads_a_certificate_and_its_key() {
        let (files, _) = self_signed_files();
        let config = server_config(&files).unwrap();
        assert_eq!(config.alpn_protocols, [b"http/1.1".to_vec()]);
    }

    #[test]
    fn reports_missing_files() {
        let (files, _) = self_signed_files();
        let missing = TlsFiles {
            cert: "/nonexistent/cert.pem".into(),
            ..files.clone()
        };
        let err = server_config(&missing).unwrap_err().to_string();
        assert!(err.contains("/nonexistent/cert.pem"), "{err}");

        let missing = TlsFiles {
            key: "/nonexistent/key.pem".into(),
            ..files
        };
        let err = server_config(&missing).unwrap_err().to_string();
        assert!(
            err.contains("private key file /nonexistent/key.pem"),
            "{err}"
        );
    }

    #[test]
    fn errors_never_quote_the_key_file() {
        let (files, _) = self_signed_files();
        let secret = "-----BEGIN PRIVATE KEY-----secret-key-material\nAAAA\n";
        let broken = TlsFiles {
            key: temp_file("key.pem", secret),
            ..files
        };
        let err = server_config(&broken).unwrap_err();
        let message = format!("{err} {err:?}");
        assert!(!message.contains("secret-key-material"), "{message}");
    }

    #[test]
    fn rejects_a_key_that_does_not_match_the_certificate() {
        let (files, _) = self_signed_files();
        let (other, _) = self_signed_files();
        let mismatched = TlsFiles {
            key: other.key,
            ..files
        };
        assert!(matches!(
            server_config(&mismatched),
            Err(TlsError::Unusable(_))
        ));
    }

    #[tokio::test]
    async fn dropping_the_listener_releases_the_port() {
        let (files, _) = self_signed_files();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = tcp.local_addr().unwrap();
        let listener =
            TlsListener::new(tcp, Certificates::from_files(&files).unwrap(), None).unwrap();
        tokio::task::yield_now().await; // lets the accept task start waiting
        drop(listener);

        // Without a new connection to wake it, the accept task must still stop.
        let rebound = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match TcpListener::bind(addr).await {
                    Ok(listener) => return listener,
                    Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                }
            }
        })
        .await;
        assert!(rebound.is_ok(), "the port stayed bound");
    }

    fn allowed(entries: &[&str]) -> AllowedClients {
        AllowedClients::parse(&entries.iter().map(|e| (*e).to_owned()).collect::<Vec<_>>()).unwrap()
    }

    /// Starts a listener answering `ok` on the MCP path, and returns its port.
    async fn serve(certificates: Certificates, clients: Option<AllowedClients>) -> u16 {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listener = TlsListener::new(tcp, certificates, clients).unwrap();
        let port = axum::serve::Listener::local_addr(&listener).unwrap().port();
        let mcp = axum::Router::new().route(&format!("{MCP_PATH}/"), get(|| async { "ok" }));
        tokio::spawn(async move { axum::serve(listener, mcp).await });
        port
    }

    #[tokio::test]
    async fn drops_clients_outside_the_allowed_ranges() {
        let (files, cert_pem) = self_signed_files();
        let certificates = Certificates::from_files(&files).unwrap();
        let client = client(&cert_pem);

        let port = serve(certificates.clone(), Some(allowed(&["10.0.0.0/8"]))).await;
        let url = format!("https://localhost:{port}{MCP_PATH}/");
        assert!(client.get(&url).send().await.is_err());

        let port = serve(certificates, Some(allowed(&["10.0.0.0/8", "127.0.0.0/8"]))).await;
        let url = format!("https://localhost:{port}{MCP_PATH}/");
        assert_eq!(client.get(&url).send().await.unwrap().status(), 200);
    }

    #[tokio::test]
    async fn validations_reach_the_challenge_certificate_despite_the_filter() {
        let (main_files, _) = self_signed_files();
        let (challenge_files, challenge_pem) = self_signed_files();
        let mut challenge = server_config(&challenge_files).unwrap();
        challenge.alpn_protocols = vec![b"acme-tls/1".to_vec()];
        let certificates = Certificates {
            main: Arc::new(server_config(&main_files).unwrap()),
            challenge: Some(Arc::new(challenge)),
        };
        let port = serve(certificates, Some(allowed(&["10.0.0.0/8"]))).await;

        // Like Let's Encrypt: only the acme-tls/1 protocol is offered.
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(challenge_pem.as_bytes()).unwrap())
            .unwrap();
        let mut config =
            rustls::ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth();
        config.alpn_protocols = vec![b"acme-tls/1".to_vec()];
        let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let tls = tokio_rustls::TlsConnector::from(Arc::new(config))
            .connect("localhost".try_into().unwrap(), tcp)
            .await
            .expect("the validation must be served the challenge certificate");
        assert_eq!(tls.get_ref().1.alpn_protocol(), Some(&b"acme-tls/1"[..]));
    }

    /// A client trusting only `cert_pem`, over the same TLS stack as the server.
    fn client(cert_pem: &str) -> reqwest::Client {
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from_pem_slice(cert_pem.as_bytes()).unwrap())
            .unwrap();
        let tls = rustls::ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        reqwest::Client::builder()
            .tls_backend_preconfigured(tls)
            .no_proxy()
            .build()
            .unwrap()
    }

    #[tokio::test]
    async fn serves_https_behind_the_token() {
        let (files, cert_pem) = self_signed_files();
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let listener =
            TlsListener::new(tcp, Certificates::from_files(&files).unwrap(), None).unwrap();
        let port = axum::serve::Listener::local_addr(&listener).unwrap().port();
        let mcp = axum::Router::new().route(&format!("{MCP_PATH}/"), get(|| async { "ok" }));
        let app = protect(mcp, Some(BearerToken::new(TOKEN)));
        tokio::spawn(async move { axum::serve(listener, app).await });

        // A client stuck before its handshake must not block the others.
        let _idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();

        let url = format!("https://localhost:{port}/mcp/");
        let client = client(&cert_pem);
        let denied = client.get(&url).send().await.unwrap();
        assert_eq!(denied.status(), 401);
        let allowed = client.get(&url).bearer_auth(TOKEN).send().await.unwrap();
        assert_eq!(allowed.status(), 200);
        assert_eq!(allowed.text().await.unwrap(), "ok");
    }
}
