//! HTTP client for the Hue bridge local API.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use reqwest::{RequestBuilder, StatusCode};
use serde::{Deserialize, Serialize, de::DeserializeOwned, de::IgnoredAny};

use super::tls;
use crate::config::AppKey;

const APP_KEY_HEADER: &str = "hue-application-key";

#[derive(Debug, thiserror::Error)]
pub enum HueError {
    #[error("nothing answers at this address ({0})")]
    Unreachable(String),
    #[error("the device at this address is not a trusted Hue bridge ({0})")]
    Untrusted(String),
    #[error("the bridge did not answer in time")]
    Timeout,
    #[error("the connection to the bridge was lost ({0})")]
    ConnectionLost(String),
    #[error("the bridge rejected the application key")]
    KeyRejected,
    #[error("no application key is configured")]
    MissingKey,
    #[error("the requested resource does not exist on the bridge")]
    NotFound,
    #[error("the bridge is busy and asked to slow down")]
    Busy,
    #[error("the bridge refused the request: {0}")]
    Refused(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("unexpected answer from the bridge: {0}")]
    Unexpected(String),
}

/// Envelope of every CLIP v2 answer, successful or not.
#[derive(Debug, Deserialize)]
struct Envelope<T> {
    #[serde(default)]
    errors: Vec<ClipError>,
    #[serde(default = "Vec::new")]
    data: Vec<T>,
}

#[derive(Debug, Deserialize)]
struct ClipError {
    description: String,
}

fn describe(errors: &[ClipError]) -> String {
    errors
        .iter()
        .map(|err| err.description.as_str())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Public identity of a bridge, readable without an application key.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct BridgeInfo {
    pub name: String,
    #[serde(rename = "bridgeid")]
    pub bridge_id: String,
    #[serde(rename = "modelid")]
    pub model_id: String,
    #[serde(rename = "swversion")]
    pub software_version: String,
    #[serde(rename = "apiversion")]
    pub api_version: String,
}

#[derive(Debug, Clone, Copy)]
pub struct ClientOptions {
    pub connect_timeout: Duration,
    pub request_timeout: Duration,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(3),
            request_timeout: Duration::from_secs(5),
        }
    }
}

#[derive(Debug, Clone)]
pub struct HueClient {
    http: reqwest::Client,
    base_url: String,
    app_key: Option<AppKey>,
    /// Set once the bridge accepted the key, even if the request then failed.
    /// Shared by the clones of this client.
    key_accepted: Arc<AtomicBool>,
}

impl HueClient {
    /// Client for the bridge at `host` (`host` or `host:port`), over verified HTTPS.
    pub fn for_host(
        host: &str,
        app_key: Option<AppKey>,
        expected_bridge_id: Option<&str>,
    ) -> anyhow::Result<Self> {
        Self::new(
            format!("https://{host}"),
            app_key,
            expected_bridge_id,
            ClientOptions::default(),
        )
    }

    pub fn new(
        base_url: impl Into<String>,
        app_key: Option<AppKey>,
        expected_bridge_id: Option<&str>,
        options: ClientOptions,
    ) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .tls_backend_preconfigured(tls::client_config(expected_bridge_id)?)
            // The bridge is a device on the local network: never go through a proxy.
            .no_proxy()
            // A bridge never redirects. Following a redirect could replay the
            // application key header outside the verified connection.
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(options.connect_timeout)
            .timeout(options.request_timeout)
            .build()?;
        Ok(Self {
            http,
            base_url: base_url.into().trim_end_matches('/').to_owned(),
            app_key,
            key_accepted: Arc::default(),
        })
    }

    pub fn has_app_key(&self) -> bool {
        self.app_key.is_some()
    }

    /// Whether the bridge has accepted the application key on some request.
    pub fn key_accepted(&self) -> bool {
        self.key_accepted.load(Ordering::Relaxed)
    }

    /// Reads the bridge identity. Works without an application key.
    pub async fn bridge_info(&self) -> Result<BridgeInfo, HueError> {
        let response = self
            .http
            .get(format!("{}/api/0/config", self.base_url))
            .send()
            .await
            .map_err(request_error)?;
        if !response.status().is_success() {
            return Err(HueError::Unexpected(format!("HTTP {}", response.status())));
        }
        response.json().await.map_err(|err| {
            if err.is_timeout() {
                HueError::Timeout
            } else {
                HueError::Unexpected("the bridge description could not be read".to_owned())
            }
        })
    }

    /// Checks that the bridge accepts the configured application key.
    pub async fn check_auth(&self) -> Result<(), HueError> {
        self.get_resources::<IgnoredAny>("bridge").await.map(drop)
    }

    /// Lists all resources of type `rtype` (`light`, `room`…) through CLIP v2.
    pub(super) async fn get_resources<T: DeserializeOwned>(
        &self,
        rtype: &str,
    ) -> Result<Vec<T>, HueError> {
        let url = format!("{}/clip/v2/resource/{rtype}", self.base_url);
        self.send(self.http.get(url)).await
    }

    /// Updates the resource `rtype`/`id` with `body` through CLIP v2.
    pub(super) async fn put_resource(
        &self,
        rtype: &str,
        id: &str,
        body: &impl Serialize,
    ) -> Result<(), HueError> {
        // Resource ids are UUIDs: anything else could change the request path.
        if id.is_empty() || !id.chars().all(|c| c.is_ascii_hexdigit() || c == '-') {
            return Err(HueError::InvalidRequest(format!(
                "{id:?} is not a resource id"
            )));
        }
        let url = format!("{}/clip/v2/resource/{rtype}/{id}", self.base_url);
        self.send::<IgnoredAny>(self.http.put(url).json(body))
            .await
            .map(drop)
    }

    /// Sends an authenticated CLIP v2 request and unwraps its envelope.
    async fn send<T: DeserializeOwned>(&self, request: RequestBuilder) -> Result<Vec<T>, HueError> {
        let key = self.app_key.as_ref().ok_or(HueError::MissingKey)?;
        let response = request
            .header(APP_KEY_HEADER, key.expose())
            .send()
            .await
            .map_err(request_error)?;
        let status = response.status();
        match status {
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => return Err(HueError::KeyRejected),
            StatusCode::NOT_FOUND => return Err(HueError::NotFound),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE => {
                return Err(HueError::Busy);
            }
            _ => {}
        }
        // Any other answer went through the key check.
        self.key_accepted.store(true, Ordering::Relaxed);
        let body = response.bytes().await.map_err(|err| {
            if err.is_timeout() {
                HueError::Timeout
            } else {
                // The bridge went away while sending the body.
                HueError::ConnectionLost(root_cause(&err))
            }
        })?;
        let envelope = serde_json::from_slice::<Envelope<T>>(&body);
        match envelope {
            // A 207 Multi-Status, or even a 200, can carry errors: the change was
            // then not applied entirely.
            Ok(envelope) if !envelope.errors.is_empty() => {
                Err(HueError::Refused(describe(&envelope.errors)))
            }
            Ok(envelope) if status.is_success() => Ok(envelope.data),
            _ if status.is_success() => Err(HueError::Unexpected(
                "the answer could not be read".to_owned(),
            )),
            _ => Err(HueError::Unexpected(format!("HTTP {status}"))),
        }
    }
}

fn request_error(err: reqwest::Error) -> HueError {
    // A connection that fails or times out means nothing answers at that address;
    // `Timeout` is kept for a bridge that accepts the connection but stays silent.
    if let Some(tls_error) = invalid_certificate(&err) {
        HueError::Untrusted(tls_error)
    } else if err.is_connect() {
        HueError::Unreachable(root_cause(&err))
    } else if err.is_timeout() {
        HueError::Timeout
    } else if err.is_request() {
        // Typically a kept-alive connection closed by a bridge that went away.
        HueError::ConnectionLost(root_cause(&err))
    } else {
        HueError::Unexpected(root_cause(&err))
    }
}

/// The certificate verification failure behind `err`, if that is what went wrong.
fn invalid_certificate(err: &reqwest::Error) -> Option<String> {
    match find_tls_error(err) {
        Some(tls @ rustls::Error::InvalidCertificate(_)) => Some(tls.to_string()),
        _ => None,
    }
}

/// Finds the TLS error in an error chain. TLS errors travel wrapped in
/// `io::Error`s, whose `source()` skips the wrapped error: look inside them too.
fn find_tls_error<'a>(err: &'a (dyn std::error::Error + 'static)) -> Option<&'a rustls::Error> {
    if let Some(tls) = err.downcast_ref::<rustls::Error>() {
        return Some(tls);
    }
    if let Some(inner) = err
        .downcast_ref::<std::io::Error>()
        .and_then(|io| io.get_ref())
        && let Some(tls) = find_tls_error(inner)
    {
        return Some(tls);
    }
    err.source().and_then(find_tls_error)
}

/// The innermost error message: the actual reason (refused, timed out…).
fn root_cause(err: &reqwest::Error) -> String {
    let mut cause: &dyn std::error::Error = err;
    while let Some(source) = cause.source() {
        cause = source;
    }
    cause.to_string()
}

#[cfg(test)]
mod tests {
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{method, path},
    };

    use super::*;
    use crate::hue::{
        lights::{LightUpdate, OnState},
        testing::{DESK_LAMP, VALID_KEY as KEY, closed_port_url, fake_bridge, received_updates},
    };

    fn client(base_url: &str, key: Option<&str>) -> HueClient {
        let options = ClientOptions {
            connect_timeout: Duration::from_millis(300),
            request_timeout: Duration::from_millis(1500),
        };
        HueClient::new(base_url, key.map(AppKey::new), None, options).unwrap()
    }

    #[tokio::test]
    async fn reads_bridge_info_without_key() {
        let bridge = fake_bridge().await;
        let info = client(&bridge.uri(), None).bridge_info().await.unwrap();
        assert_eq!(
            info,
            BridgeInfo {
                name: "Hue Bridge".to_owned(),
                bridge_id: "ECB5FAFFFE13AF9C".to_owned(),
                model_id: "BSB002".to_owned(),
                software_version: "1978545030".to_owned(),
                api_version: "1.78.0".to_owned(),
            }
        );
    }

    #[tokio::test]
    async fn accepts_valid_key() {
        let bridge = fake_bridge().await;
        client(&bridge.uri(), Some(KEY)).check_auth().await.unwrap();
    }

    #[tokio::test]
    async fn reports_rejected_key() {
        let bridge = fake_bridge().await;
        let err = client(&bridge.uri(), Some("wrong")).check_auth().await;
        assert!(matches!(err, Err(HueError::KeyRejected)), "{err:?}");
    }

    #[tokio::test]
    async fn reports_missing_key_without_calling_the_bridge() {
        let err = client("http://127.0.0.1:9", None).check_auth().await;
        assert!(matches!(err, Err(HueError::MissingKey)), "{err:?}");
    }

    #[tokio::test]
    async fn reports_unreachable_bridge() {
        let err = client(&closed_port_url(), Some(KEY)).bridge_info().await;
        assert!(matches!(err, Err(HueError::Unreachable(_))), "{err:?}");
    }

    #[tokio::test]
    async fn reports_timeout_within_the_configured_delay() {
        let bridge = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(10)))
            .mount(&bridge)
            .await;

        let started = std::time::Instant::now();
        let err = client(&bridge.uri(), Some(KEY)).bridge_info().await;
        assert!(matches!(err, Err(HueError::Timeout)), "{err:?}");
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[tokio::test]
    async fn never_follows_redirects_with_the_key() {
        let elsewhere = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&elsewhere)
            .await;
        let bridge = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(307).insert_header("Location", elsewhere.uri().as_str()),
            )
            .mount(&bridge)
            .await;

        let err = client(&bridge.uri(), Some(KEY)).check_auth().await;
        assert!(matches!(err, Err(HueError::Unexpected(_))), "{err:?}");
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn reports_unexpected_answer() {
        let bridge = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&bridge)
            .await;
        let err = client(&bridge.uri(), None).bridge_info().await;
        assert!(matches!(err, Err(HueError::Unexpected(_))), "{err:?}");
    }

    #[tokio::test]
    async fn errors_never_contain_the_key() {
        let bridge = fake_bridge().await;
        let secret = "super-secret-key";
        let err = client(&bridge.uri(), Some(secret))
            .check_auth()
            .await
            .unwrap_err();
        assert!(!format!("{err} {err:?}").contains(secret));
    }

    #[tokio::test]
    async fn lists_lights() {
        let bridge = fake_bridge().await;
        let lights = client(&bridge.uri(), Some(KEY)).lights().await.unwrap();
        let names: Vec<_> = lights.iter().map(|l| l.metadata.name.as_str()).collect();
        assert_eq!(names, ["Desk lamp", "Hallway", "Plug"]);
    }

    #[tokio::test]
    async fn sends_light_updates_with_the_key() {
        let bridge = fake_bridge().await;
        let update = LightUpdate {
            on: Some(OnState { on: false }),
            ..LightUpdate::default()
        };
        client(&bridge.uri(), Some(KEY))
            .update_light(DESK_LAMP, &update)
            .await
            .unwrap();
        assert_eq!(
            received_updates(&bridge).await,
            [(
                DESK_LAMP.to_owned(),
                serde_json::json!({"on": {"on": false}})
            )]
        );
    }

    #[tokio::test]
    async fn rejects_ids_that_would_change_the_path() {
        let bridge = fake_bridge().await;
        let client = client(&bridge.uri(), Some(KEY));
        for id in ["", "../bridge", "abc/def", "abc?x=1"] {
            let err = client.update_light(id, &LightUpdate::default()).await;
            assert!(
                matches!(err, Err(HueError::InvalidRequest(_))),
                "{id}: {err:?}"
            );
        }
        assert!(bridge.received_requests().await.unwrap().is_empty());
    }

    async fn bridge_answering(status: u16, body: &str) -> MockServer {
        let bridge = MockServer::start().await;
        Mock::given(path("/clip/v2/resource/light"))
            .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/json"))
            .mount(&bridge)
            .await;
        bridge
    }

    #[tokio::test]
    async fn reports_errors_listed_by_the_bridge() {
        let body = r#"{"data":[],"errors":[{"description":"device (light) is \"soft off\", command (on) may not have effect"}]}"#;
        for status in [207, 400] {
            let bridge = bridge_answering(status, body).await;
            let err = client(&bridge.uri(), Some(KEY)).lights().await;
            assert!(
                matches!(&err, Err(HueError::Refused(msg)) if msg.contains("soft off")),
                "{status}: {err:?}"
            );
        }
    }

    #[tokio::test]
    async fn maps_clip_status_codes() {
        let bridge =
            bridge_answering(404, r#"{"data":[],"errors":[{"description":"Not Found"}]}"#).await;
        let err = client(&bridge.uri(), Some(KEY)).lights().await;
        assert!(matches!(err, Err(HueError::NotFound)), "{err:?}");

        for status in [429, 503] {
            let bridge = bridge_answering(status, "").await;
            let err = client(&bridge.uri(), Some(KEY)).lights().await;
            assert!(matches!(err, Err(HueError::Busy)), "{status}: {err:?}");
        }

        let bridge = bridge_answering(500, "<html>error</html>").await;
        let err = client(&bridge.uri(), Some(KEY)).lights().await;
        assert!(
            matches!(&err, Err(HueError::Unexpected(msg)) if msg.contains("500")),
            "{err:?}"
        );
    }

    #[tokio::test]
    async fn rejected_key_on_lights() {
        let bridge = fake_bridge().await;
        let err = client(&bridge.uri(), Some("wrong")).lights().await;
        assert!(matches!(err, Err(HueError::KeyRejected)), "{err:?}");
    }

    #[tokio::test]
    async fn reports_a_body_cut_short_as_a_lost_connection() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let _ = socket.read(&mut request).await;
            // Promises 100 bytes, sends a few, then hangs up.
            let _ = socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n{\"data\":")
                .await;
        });

        let client = client(&format!("http://{addr}"), Some(KEY));
        let err = client.lights().await;
        assert!(matches!(err, Err(HueError::ConnectionLost(_))), "{err:?}");
        assert!(client.key_accepted());
    }

    #[tokio::test]
    async fn remembers_whether_the_key_was_accepted() {
        let bridge = fake_bridge().await;
        let rejected = client(&bridge.uri(), Some("wrong"));
        let _ = rejected.lights().await;
        assert!(!rejected.key_accepted());

        let accepted = client(&bridge.uri(), Some(KEY));
        accepted.lights().await.unwrap();
        // Clones share what was learnt.
        assert!(accepted.clone().key_accepted());
    }
}
