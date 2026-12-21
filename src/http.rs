//! The HTTP side of the MCP server: listen address, TLS and client authentication.

mod auth;
mod tls;

use std::{net::SocketAddr, path::PathBuf};

use axum::{Router, middleware};

pub use auth::BearerToken;
pub use tls::{TlsListener, server_config};

/// Listen address (`ip:port`).
pub const BIND_ENV: &str = "HUE_MCP_BIND";
/// PEM file holding the server certificate chain.
pub const TLS_CERT_ENV: &str = "HUE_MCP_TLS_CERT";
/// PEM file holding the server private key.
pub const TLS_KEY_ENV: &str = "HUE_MCP_TLS_KEY";
/// Bearer token clients must present.
pub const TOKEN_ENV: &str = "HUE_MCP_TOKEN";
/// Host names clients use to reach the server, comma-separated.
pub const ALLOWED_HOSTS_ENV: &str = "HUE_MCP_ALLOWED_HOSTS";

/// Loopback only by default: exposing the server needs TLS and a token.
pub const DEFAULT_BIND: &str = "127.0.0.1:8080";
pub const MCP_PATH: &str = "/mcp";
/// Shortest accepted token: about 192 bits once base64-encoded.
pub const MIN_TOKEN_LEN: usize = 32;
/// Always accepted in the `Host` header, as rmcp does by default.
const LOOPBACK_HOSTS: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TlsFiles {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpConfig {
    pub bind: SocketAddr,
    pub tls: Option<TlsFiles>,
    pub token: Option<BearerToken>,
    /// Host names accepted on top of the loopback ones.
    pub extra_hosts: Vec<String>,
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum HttpConfigError {
    #[error("invalid {BIND_ENV} value {0:?}: use ip:port, e.g. 0.0.0.0:8443")]
    InvalidBind(String),
    #[error("{set} is set but {missing} is not: set both to enable TLS, or neither")]
    PartialTls {
        set: &'static str,
        missing: &'static str,
    },
    #[error(
        "{TOKEN_ENV} is too short ({0} characters): use at least {MIN_TOKEN_LEN}, e.g. the output of `openssl rand -base64 32`"
    )]
    ShortToken(usize),
    #[error(
        "{TOKEN_ENV} holds characters an HTTP header cannot carry as is: use printable ASCII without spaces, e.g. the output of `openssl rand -base64 32`"
    )]
    UnsendableToken,
    #[error(
        "{BIND_ENV}={bind} accepts connections from other machines, which needs {}. Set them (see the README), or listen on 127.0.0.1",
        .missing.join(", ")
    )]
    Exposed {
        bind: SocketAddr,
        missing: Vec<&'static str>,
    },
}

impl HttpConfig {
    pub fn from_env() -> Result<Self, HttpConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Builds the configuration from any variable source. Blank values count as unset.
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, HttpConfigError> {
        let get = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_owned())
                .filter(|value| !value.is_empty())
        };

        let bind_value = get(BIND_ENV).unwrap_or_else(|| DEFAULT_BIND.to_owned());
        let bind: SocketAddr = bind_value
            .parse()
            .map_err(|_| HttpConfigError::InvalidBind(bind_value))?;

        let tls = match (get(TLS_CERT_ENV), get(TLS_KEY_ENV)) {
            (Some(cert), Some(key)) => Some(TlsFiles {
                cert: cert.into(),
                key: key.into(),
            }),
            (None, None) => None,
            (Some(_), None) => {
                return Err(HttpConfigError::PartialTls {
                    set: TLS_CERT_ENV,
                    missing: TLS_KEY_ENV,
                });
            }
            (None, Some(_)) => {
                return Err(HttpConfigError::PartialTls {
                    set: TLS_KEY_ENV,
                    missing: TLS_CERT_ENV,
                });
            }
        };

        let token = match get(TOKEN_ENV) {
            // Clients send it in a header: anything else could never match.
            Some(token) if !token.bytes().all(|byte| byte.is_ascii_graphic()) => {
                return Err(HttpConfigError::UnsendableToken);
            }
            Some(token) if token.len() < MIN_TOKEN_LEN => {
                return Err(HttpConfigError::ShortToken(token.len()));
            }
            token => token.map(BearerToken::new),
        };

        let extra_hosts: Vec<String> = get(ALLOWED_HOSTS_ENV)
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(str::to_owned)
            .collect();

        if !bind.ip().is_loopback() {
            let mut missing = Vec::new();
            if tls.is_none() {
                missing.push("TLS (HUE_MCP_TLS_CERT and HUE_MCP_TLS_KEY)");
            }
            if token.is_none() {
                missing.push(TOKEN_ENV);
            }
            if extra_hosts.is_empty() {
                missing.push(ALLOWED_HOSTS_ENV);
            }
            if !missing.is_empty() {
                return Err(HttpConfigError::Exposed { bind, missing });
            }
        }

        Ok(Self {
            bind,
            tls,
            token,
            extra_hosts,
        })
    }

    /// Host names accepted in the `Host` header: the guard against DNS rebinding.
    pub fn allowed_hosts(&self) -> Vec<String> {
        LOOPBACK_HOSTS
            .iter()
            .map(|host| (*host).to_owned())
            .chain(self.extra_hosts.iter().cloned())
            .collect()
    }

    pub fn scheme(&self) -> &'static str {
        if self.tls.is_some() { "https" } else { "http" }
    }
}

/// Puts `router` behind the bearer token, when one is set.
pub fn protect(router: Router, token: Option<BearerToken>) -> Router {
    match token {
        Some(token) => router.layer(middleware::from_fn_with_state(token, auth::require_token)),
        None => router,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn config(vars: &[(&str, &str)]) -> Result<HttpConfig, HttpConfigError> {
        HttpConfig::from_lookup(|name| {
            vars.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| (*value).to_owned())
        })
    }

    #[test]
    fn defaults_to_plain_http_on_loopback() {
        let config = config(&[]).unwrap();
        assert_eq!(config.bind, DEFAULT_BIND.parse().unwrap());
        assert_eq!((&config.tls, &config.token), (&None, &None));
        assert_eq!(config.allowed_hosts(), ["localhost", "127.0.0.1", "::1"]);
    }

    #[test]
    fn reads_every_setting() {
        let config = config(&[
            (BIND_ENV, "0.0.0.0:8443"),
            (TLS_CERT_ENV, "/etc/hue-mcp/cert.pem"),
            (TLS_KEY_ENV, " /etc/hue-mcp/key.pem "),
            (TOKEN_ENV, TOKEN),
            (ALLOWED_HOSTS_ENV, "hue.lan, 192.168.1.20:8443,,"),
        ])
        .unwrap();
        assert_eq!(config.scheme(), "https");
        assert_eq!(
            config.tls.unwrap().key,
            PathBuf::from("/etc/hue-mcp/key.pem")
        );
        assert!(config.token.unwrap().matches(TOKEN));
        assert_eq!(config.extra_hosts, ["hue.lan", "192.168.1.20:8443"]);
    }

    #[test]
    fn refuses_to_expose_the_server_without_tls_token_and_hosts() {
        let err = config(&[(BIND_ENV, "0.0.0.0:8443")]).unwrap_err();
        let message = err.to_string();
        for expected in [TLS_CERT_ENV, TLS_KEY_ENV, TOKEN_ENV, ALLOWED_HOSTS_ENV] {
            assert!(message.contains(expected), "{message}");
        }

        let err = config(&[
            (BIND_ENV, "192.168.1.20:8443"),
            (TOKEN_ENV, TOKEN),
            (ALLOWED_HOSTS_ENV, "hue.lan"),
        ])
        .unwrap_err();
        assert!(
            matches!(&err, HttpConfigError::Exposed { missing, .. } if missing.len() == 1),
            "{err}"
        );
    }

    #[test]
    fn loopback_needs_neither_tls_nor_token() {
        for bind in ["127.0.0.1:8080", "[::1]:8080"] {
            assert!(config(&[(BIND_ENV, bind)]).is_ok(), "{bind}");
        }
    }

    #[test]
    fn rejects_half_a_tls_setting() {
        let err = config(&[(TLS_CERT_ENV, "cert.pem")]).unwrap_err();
        assert_eq!(
            err,
            HttpConfigError::PartialTls {
                set: TLS_CERT_ENV,
                missing: TLS_KEY_ENV
            }
        );
    }

    #[test]
    fn rejects_bad_bind_and_short_tokens_without_echoing_them() {
        assert!(matches!(
            config(&[(BIND_ENV, "8080")]),
            Err(HttpConfigError::InvalidBind(_))
        ));
        let err = config(&[(TOKEN_ENV, "short-secret")]).unwrap_err();
        let message = format!("{err} {err:?}");
        assert!(!message.contains("short-secret"), "{message}");
        assert!(message.contains("12 characters"), "{message}");
    }

    #[test]
    fn rejects_tokens_a_header_cannot_carry_without_echoing_them() {
        for token in [
            "ééééééééééééééééééééééééééééééééé",
            "0123456789abcdef\n0123456789abcdef",
            "0123456789abcdef 0123456789abcdef",
        ] {
            let err = config(&[(TOKEN_ENV, token)]).unwrap_err();
            assert_eq!(err, HttpConfigError::UnsendableToken, "{token:?}");
            assert!(!err.to_string().contains("0123456789abcdef"));
        }
    }

    #[test]
    fn debug_output_never_contains_the_token() {
        let config = config(&[(TOKEN_ENV, TOKEN)]).unwrap();
        let debug = format!("{config:?}");
        assert!(!debug.contains(TOKEN), "token leaked in: {debug}");
    }
}
