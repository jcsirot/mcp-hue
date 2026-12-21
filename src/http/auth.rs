//! Bearer token authentication of MCP clients.

use std::{fmt, sync::Arc};

use axum::{
    extract::{Request, State},
    http::{StatusCode, header},
    middleware::Next,
    response::{IntoResponse, Response},
};
use subtle::ConstantTimeEq;

/// The token clients must present. It is a secret: `Debug` never prints it.
#[derive(Clone, PartialEq, Eq)]
pub struct BearerToken(Arc<str>);

impl BearerToken {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into().into())
    }

    /// Compares in constant time, so that timing does not reveal the token.
    pub fn matches(&self, presented: &str) -> bool {
        self.0.as_bytes().ct_eq(presented.as_bytes()).into()
    }
}

impl fmt::Debug for BearerToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("BearerToken(***)")
    }
}

/// The credentials of an `Authorization: Bearer <token>` header.
fn bearer_credentials(request: &Request) -> Option<&str> {
    let value = request
        .headers()
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?;
    let (scheme, credentials) = value.split_once(' ')?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| credentials.trim())
}

pub async fn require_token(
    State(token): State<BearerToken>,
    request: Request,
    next: Next,
) -> Response {
    match bearer_credentials(&request) {
        Some(presented) if token.matches(presented) => next.run(request).await,
        Some(_) => {
            tracing::warn!("rejected a request with an invalid bearer token");
            unauthorized(r#"Bearer realm="hue-mcp", error="invalid_token""#)
        }
        None => unauthorized(r#"Bearer realm="hue-mcp""#),
    }
}

fn unauthorized(challenge: &'static str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, challenge)],
        "Missing or invalid bearer token: send `Authorization: Bearer <HUE_MCP_TOKEN>`.\n",
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use axum::{body::Body, http::Request as HttpRequest, routing::get};
    use tower::ServiceExt;

    use super::*;
    use crate::http::{MCP_PATH, protect};

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn app(token: Option<&str>) -> axum::Router {
        let mcp = axum::Router::new().route(&format!("{MCP_PATH}/"), get(|| async { "ok" }));
        protect(mcp, token.map(BearerToken::new))
    }

    async fn status(
        app: axum::Router,
        authorization: Option<&str>,
    ) -> (StatusCode, Option<String>) {
        let mut request = HttpRequest::get("/mcp/");
        if let Some(value) = authorization {
            request = request.header(header::AUTHORIZATION, value);
        }
        let response = app
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let challenge = response
            .headers()
            .get(header::WWW_AUTHENTICATE)
            .map(|value| value.to_str().unwrap().to_owned());
        (response.status(), challenge)
    }

    #[tokio::test]
    async fn accepts_the_right_token() {
        for value in [format!("Bearer {TOKEN}"), format!("bearer  {TOKEN} ")] {
            let (code, _) = status(app(Some(TOKEN)), Some(&value)).await;
            assert_eq!(code, StatusCode::OK, "{value}");
        }
    }

    #[tokio::test]
    async fn rejects_missing_or_wrong_tokens() {
        let cases = [
            (None, false),
            (Some("Basic dXNlcjpwYXNz"), false),
            (Some("Bearer"), false),
            (Some("Bearer wrong-token"), true),
            (Some(&TOKEN[..31]), false),
        ];
        for (authorization, invalid) in cases {
            let (code, challenge) = status(app(Some(TOKEN)), authorization).await;
            assert_eq!(code, StatusCode::UNAUTHORIZED, "{authorization:?}");
            let challenge = challenge.unwrap();
            assert!(challenge.starts_with("Bearer "), "{challenge}");
            assert_eq!(
                challenge.contains("invalid_token"),
                invalid,
                "{authorization:?}"
            );
        }
    }

    #[tokio::test]
    async fn rejects_a_prefix_of_the_token() {
        let value = format!("Bearer {}", &TOKEN[..TOKEN.len() - 1]);
        let (code, _) = status(app(Some(TOKEN)), Some(&value)).await;
        assert_eq!(code, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn without_a_token_everything_passes() {
        let (code, _) = status(app(None), None).await;
        assert_eq!(code, StatusCode::OK);
    }
}
