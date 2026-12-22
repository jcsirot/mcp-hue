//! MCP server definition: the tools exposed to clients.

mod groups;
mod lights;
mod lookup;
mod readback;

use std::{fmt, future::Future, pin::Pin, sync::Arc};

use rmcp::{
    Json, ServerHandler,
    handler::server::wrapper::Parameters,
    model::{Implementation, ServerCapabilities, ServerConfig},
    schemars::{self, JsonSchema},
    tool, tool_handler, tool_router,
};
use serde::Serialize;
use tokio::sync::Mutex;

use crate::{
    config::{APP_KEY_ENV, AppKey, BRIDGE_HOST_ENV, BRIDGE_ID_ENV, Config},
    hue::{
        BridgeInfo, HueClient, HueError,
        discovery::{self, DiscoveredBridge, DiscoveryError},
    },
};

#[derive(Debug, Clone)]
pub struct HueServer {
    source: BridgeSource,
    /// Kept apart from `source`: a key can be configured while no bridge is known.
    key_configured: bool,
}

#[derive(Debug, Clone)]
enum BridgeSource {
    /// Address set through `HUE_BRIDGE_HOST`.
    Configured(Bridge),
    /// Address found through mDNS, shared by all sessions.
    Discovered(Arc<Discovery>),
}

#[derive(Debug, Clone)]
struct Bridge {
    address: String,
    client: HueClient,
    /// Announced bridge id, for a discovered bridge.
    bridge_id: Option<String>,
    /// Identifies the cache entry this bridge came from (0 when configured).
    generation: u64,
}

type FindFuture = Pin<Box<dyn Future<Output = Result<DiscoveredBridge, DiscoveryError>> + Send>>;
type FindFn = Arc<dyn Fn(Option<String>) -> FindFuture + Send + Sync>;
type ConnectFn =
    Arc<dyn Fn(&DiscoveredBridge, Option<AppKey>) -> anyhow::Result<HueClient> + Send + Sync>;

/// Finds the bridge on first use, then keeps its address until it stops answering.
struct Discovery {
    app_key: Option<AppKey>,
    /// `HUE_BRIDGE_ID`, if set.
    expected_bridge_id: Option<String>,
    find: FindFn,
    connect: ConnectFn,
    cache: Mutex<Cache>,
}

#[derive(Default)]
struct Cache {
    bridge: Option<Bridge>,
    /// Incremented each time a new bridge is remembered.
    generation: u64,
    /// Id of the bridge that accepted the application key. Kept for the life of
    /// the server, across failed searches: the key is never sent to another bridge.
    pinned_bridge_id: Option<String>,
}

impl fmt::Debug for Discovery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Discovery")
            .field("app_key", &self.app_key)
            .field("expected_bridge_id", &self.expected_bridge_id)
            .finish_non_exhaustive()
    }
}

enum DiscoveryFailure {
    Search {
        error: DiscoveryError,
        /// Set when the search was restricted to the bridge that accepted the key,
        /// rather than to `HUE_BRIDGE_ID`.
        pinned_bridge_id: Option<String>,
    },
    Client(String),
}

impl Discovery {
    /// The remembered bridge, or the result of a new search if none is remembered.
    async fn bridge(&self) -> Result<Bridge, DiscoveryFailure> {
        let mut cache = self.cache.lock().await;
        if let Some(bridge) = &cache.bridge {
            return Ok(bridge.clone());
        }
        self.search(&mut cache).await
    }

    /// Replaces `stale`, which stopped answering. If another caller already
    /// replaced it, that replacement is reused instead of searching again.
    async fn refresh(&self, stale: &Bridge) -> Result<Bridge, DiscoveryFailure> {
        let mut cache = self.cache.lock().await;
        if let Some(bridge) = &cache.bridge
            && bridge.generation != stale.generation
        {
            return Ok(bridge.clone());
        }
        self.search(&mut cache).await
    }

    /// Remembers that `bridge` accepted the application key.
    async fn pin(&self, bridge: &Bridge) {
        let mut cache = self.cache.lock().await;
        if cache.pinned_bridge_id.is_none()
            && let Some(id) = &bridge.bridge_id
        {
            tracing::info!(bridge_id = %id, "Hue bridge accepted the key; later searches are restricted to it");
            cache.pinned_bridge_id = Some(id.clone());
        }
    }

    /// Searches the network. A failed search forgets the stale bridge but not the
    /// pinned bridge id.
    async fn search(&self, cache: &mut Cache) -> Result<Bridge, DiscoveryFailure> {
        cache.bridge = None;
        let pinned_bridge_id = match &self.expected_bridge_id {
            Some(_) => None,
            None => cache.pinned_bridge_id.clone(),
        };
        let expected = self.expected_bridge_id.clone().or(pinned_bridge_id.clone());
        let found = (self.find)(expected)
            .await
            .map_err(|error| DiscoveryFailure::Search {
                error,
                pinned_bridge_id,
            })?;
        tracing::info!(bridge_id = %found.bridge_id, host = %found.host, "Hue bridge discovered via mDNS");
        let client = (self.connect)(&found, self.app_key.clone())
            .map_err(|err| DiscoveryFailure::Client(format!("{err:#}")))?;
        cache.generation += 1;
        let bridge = Bridge {
            address: found.host,
            client,
            bridge_id: Some(found.bridge_id),
            generation: cache.generation,
        };
        cache.bridge = Some(bridge.clone());
        Ok(bridge)
    }
}

/// Why a tool could not do its job.
#[derive(Debug)]
pub enum ToolError {
    Hue(HueError),
    /// The request cannot be served as asked; the message says why.
    Invalid(String),
}

impl From<HueError> for ToolError {
    fn from(err: HueError) -> Self {
        Self::Hue(err)
    }
}

/// How the bridge address was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AddressSource {
    /// Set through the `HUE_BRIDGE_HOST` environment variable.
    Configured,
    /// Found on the local network through mDNS.
    Discovered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BridgeDetails {
    pub name: String,
    pub bridge_id: String,
    pub model_id: String,
    pub software_version: String,
    pub api_version: String,
}

impl From<BridgeInfo> for BridgeDetails {
    fn from(info: BridgeInfo) -> Self {
        Self {
            name: info.name,
            bridge_id: info.bridge_id,
            model_id: info.model_id,
            software_version: info.software_version,
            api_version: info.api_version,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BridgeStatus {
    /// Address used to reach the bridge, if known.
    pub address: Option<String>,
    pub address_source: Option<AddressSource>,
    /// Whether the bridge answered on the network.
    pub reachable: bool,
    /// Whether an application key is configured on the server.
    pub key_configured: bool,
    /// Whether the bridge accepted the application key.
    pub authenticated: bool,
    /// Bridge identity, when it is reachable.
    pub bridge: Option<BridgeDetails>,
    /// Human-readable summary, including what to do when something is wrong.
    pub message: String,
}

impl HueServer {
    pub fn new(config: &Config) -> anyhow::Result<Self> {
        if let Some(host) = &config.bridge_host {
            let client =
                HueClient::for_host(host, config.app_key.clone(), config.bridge_id.as_deref())?;
            return Ok(Self::configured(host, client));
        }

        let find: FindFn = Arc::new(|expected_bridge_id: Option<String>| {
            Box::pin(async move {
                discovery::discover(expected_bridge_id.as_deref(), discovery::DISCOVERY_TIMEOUT)
                    .await
            })
        });
        // The certificate must match the announced bridge id (or the configured one,
        // which the search already required the announcement to match).
        let connect: ConnectFn = Arc::new(|found: &DiscoveredBridge, app_key| {
            HueClient::for_host(&found.host, app_key, Some(&found.bridge_id))
        });
        Ok(Self::discovered(config, find, connect))
    }

    fn configured(address: &str, client: HueClient) -> Self {
        Self {
            key_configured: client.has_app_key(),
            source: BridgeSource::Configured(Bridge {
                address: address.to_owned(),
                client,
                bridge_id: None,
                generation: 0,
            }),
        }
    }

    fn discovered(config: &Config, find: FindFn, connect: ConnectFn) -> Self {
        Self {
            key_configured: config.app_key.is_some(),
            source: BridgeSource::Discovered(Arc::new(Discovery {
                app_key: config.app_key.clone(),
                expected_bridge_id: config.bridge_id.clone(),
                find,
                connect,
                cache: Mutex::default(),
            })),
        }
    }

    async fn status(&self) -> BridgeStatus {
        let discovery = match &self.source {
            BridgeSource::Configured(bridge) => {
                return self.check(bridge, AddressSource::Configured).await;
            }
            BridgeSource::Discovered(discovery) => discovery,
        };

        let bridge = match discovery.bridge().await {
            Ok(bridge) => bridge,
            Err(failure) => return self.discovery_failed(failure),
        };
        let status = self.check_discovered(discovery, &bridge).await;
        if status.reachable {
            return status;
        }

        // The remembered address may be stale (new DHCP lease…): search again once.
        match discovery.refresh(&bridge).await {
            Ok(fresh) if fresh.address != bridge.address => {
                self.check_discovered(discovery, &fresh).await
            }
            Ok(_) => status,
            Err(failure) => {
                let mut status = status;
                status.message = format!(
                    "{} A new mDNS search failed too: {}",
                    status.message,
                    self.discovery_failed(failure).message
                );
                status
            }
        }
    }

    /// Checks a discovered bridge and, once it accepts the key, pins its id.
    async fn check_discovered(&self, discovery: &Discovery, bridge: &Bridge) -> BridgeStatus {
        let status = self.check(bridge, AddressSource::Discovered).await;
        if status.authenticated {
            discovery.pin(bridge).await;
        }
        status
    }

    fn discovery_failed(&self, failure: DiscoveryFailure) -> BridgeStatus {
        let message = match failure {
            DiscoveryFailure::Search {
                error: err @ DiscoveryError::NotFoundWithId { .. },
                pinned_bridge_id: Some(pinned),
            } => format!(
                "The bridge used so far ({pinned}) no longer answers: {err}. The server does not send the application key to another bridge. Check the bridge, or set {BRIDGE_ID_ENV} or {BRIDGE_HOST_ENV} and restart the server to use another one."
            ),
            DiscoveryFailure::Search {
                error: err @ DiscoveryError::NotFound,
                ..
            } => format!(
                "{BRIDGE_HOST_ENV} is not set and {err} through mDNS. Check that the server is on the same network as the bridge (a VPN or a virtual machine network can block multicast), or set {BRIDGE_HOST_ENV} to the bridge IP address."
            ),
            DiscoveryFailure::Search {
                error: err @ DiscoveryError::Ambiguous(_),
                ..
            } => format!(
                "{BRIDGE_HOST_ENV} is not set and {err}. Set {BRIDGE_ID_ENV} to pick one, or set {BRIDGE_HOST_ENV}."
            ),
            DiscoveryFailure::Search {
                error: err @ DiscoveryError::NotFoundWithId { .. },
                ..
            } => format!(
                "{BRIDGE_HOST_ENV} is not set and {err}. Check {BRIDGE_ID_ENV}, or set {BRIDGE_HOST_ENV}."
            ),
            DiscoveryFailure::Search {
                error: err @ DiscoveryError::Unavailable(_),
                ..
            } => format!(
                "{BRIDGE_HOST_ENV} is not set and {err}. Set {BRIDGE_HOST_ENV} to the bridge IP address."
            ),
            DiscoveryFailure::Client(err) => {
                format!("A bridge was discovered but the client could not be set up: {err}.")
            }
        };
        BridgeStatus {
            address: None,
            address_source: None,
            reachable: false,
            key_configured: self.key_configured,
            authenticated: false,
            bridge: None,
            message,
        }
    }

    /// Runs `op` against the bridge. A discovered bridge that stopped answering is
    /// searched again once, and a bridge that served the request is pinned.
    async fn with_client<T, F, Fut>(&self, op: F) -> Result<T, String>
    where
        F: Fn(HueClient) -> Fut,
        Fut: Future<Output = Result<T, ToolError>>,
    {
        let discovery = match &self.source {
            BridgeSource::Configured(bridge) => {
                return op(bridge.client.clone())
                    .await
                    .map_err(|err| tool_error_message(err, &bridge.address));
            }
            BridgeSource::Discovered(discovery) => discovery,
        };
        let bridge = discovery
            .bridge()
            .await
            .map_err(|failure| self.discovery_failed(failure).message)?;
        let result = op(bridge.client.clone()).await;
        // Pinned as soon as the key is accepted, even if the tool then failed:
        // the key must never be sent to another bridge afterwards.
        if bridge.client.key_accepted() {
            discovery.pin(&bridge).await;
        }
        let (bridge, result) = match result {
            // The bridge may have moved (new DHCP lease…): look for it again. Tools
            // only set states, so repeating a change that did go through is harmless.
            Err(ToolError::Hue(
                err @ (HueError::Unreachable(_) | HueError::Timeout | HueError::ConnectionLost(_)),
            )) => {
                let fresh = match discovery.refresh(&bridge).await {
                    Ok(fresh) if fresh.address != bridge.address => fresh,
                    Ok(_) => {
                        return Err(tool_error_message(ToolError::Hue(err), &bridge.address));
                    }
                    Err(failure) => return Err(self.discovery_failed(failure).message),
                };
                let result = op(fresh.client.clone()).await;
                if fresh.client.key_accepted() {
                    discovery.pin(&fresh).await;
                }
                (fresh, result)
            }
            result => (bridge, result),
        };
        result.map_err(|err| tool_error_message(err, &bridge.address))
    }

    async fn check(&self, bridge: &Bridge, source: AddressSource) -> BridgeStatus {
        let mut status = BridgeStatus {
            address: Some(bridge.address.clone()),
            address_source: Some(source),
            reachable: false,
            key_configured: self.key_configured,
            authenticated: false,
            bridge: None,
            message: String::new(),
        };

        match bridge.client.bridge_info().await {
            Ok(info) => {
                status.reachable = true;
                status.bridge = Some(info.into());
            }
            Err(err) => {
                status.message =
                    format!("Cannot connect to the bridge at {}: {err}.", bridge.address);
                return status;
            }
        }

        status.message = match bridge.client.check_auth().await {
            Ok(()) => {
                status.authenticated = true;
                "The bridge is reachable and the application key is accepted.".to_owned()
            }
            Err(HueError::MissingKey) => format!(
                "The bridge is reachable but no application key is configured. Create one (see the README), set {APP_KEY_ENV} and restart the server."
            ),
            Err(HueError::KeyRejected) => format!(
                "The bridge is reachable but rejected the application key. Check {APP_KEY_ENV} or create a new key (see the README)."
            ),
            Err(err) => format!("The bridge is reachable but the key could not be checked: {err}."),
        };
        status
    }
}

/// What to tell the client when a tool fails, including what to do about it.
fn tool_error_message(err: ToolError, address: &str) -> String {
    let err = match err {
        ToolError::Invalid(message) => return message,
        ToolError::Hue(err) => err,
    };
    match err {
        HueError::MissingKey => format!(
            "No application key is configured. Create one (see the README), set {APP_KEY_ENV} and restart the server."
        ),
        HueError::KeyRejected => format!(
            "The bridge rejected the application key. Check {APP_KEY_ENV} or create a new key (see the README)."
        ),
        HueError::Unreachable(_)
        | HueError::Untrusted(_)
        | HueError::Timeout
        | HueError::ConnectionLost(_) => format!(
            "Cannot reach the bridge at {address}: {err}. Call bridge_status for a diagnosis."
        ),
        HueError::NotFound => {
            "The light or group no longer exists on the bridge: call list_lights or list_groups to get current ids."
                .to_owned()
        }
        HueError::Busy => {
            "The bridge is receiving too many requests: wait a second and try again.".to_owned()
        }
        HueError::Refused(_) | HueError::InvalidRequest(_) | HueError::Unexpected(_) => {
            format!("{err}.")
        }
    }
}

#[tool_router]
impl HueServer {
    #[tool(description = "Check that the Hue MCP server is up. Returns \"pong\".")]
    fn ping(&self) -> String {
        "pong".to_owned()
    }

    #[tool(
        description = "Diagnose the connection to the Philips Hue bridge: whether it is reachable, how its address was found, whether the application key is accepted, and the bridge name, model, id and software version."
    )]
    async fn bridge_status(&self) -> Json<BridgeStatus> {
        Json(self.status().await)
    }

    #[tool(
        description = "List the lights connected to the Hue bridge with their id, name and current state: on or off, brightness, colour temperature or colour, and what each light supports.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_lights(&self) -> Result<Json<lights::LightList>, String> {
        self.with_client(|client| async move { lights::list(&client).await })
            .await
            .map(Json)
    }

    #[tool(
        description = "Change one light: turn it on or off, set its brightness, its white colour temperature or its colour, optionally with a transition. The light is given by id or by name, as listed by list_lights. The top-level settings of the result are what was requested; `state` is what the light shows afterwards, final only if `state_settled` is true.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_light(
        &self,
        Parameters(params): Parameters<lights::SetLightParams>,
    ) -> Result<Json<lights::SetLightResult>, String> {
        let change = params.validate()?;
        self.with_client(|client| {
            let change = change.clone();
            async move { lights::apply(&client, &change).await }
        })
        .await
        .map(Json)
    }
    #[tool(
        description = "List the rooms and zones of the Hue bridge, plus `All lights` (every light), with whether their lights are on, their average brightness and the lights they contain. The average comes from the bridge and only counts lights that are on: a light that is off is ignored, even if it remembers a brightness.",
        annotations(read_only_hint = true, open_world_hint = false)
    )]
    async fn list_groups(&self) -> Result<Json<groups::GroupList>, String> {
        self.with_client(|client| async move { groups::list(&client).await })
            .await
            .map(Json)
    }

    #[tool(
        description = "Change every light of a room, a zone or the whole home at once: turn them on or off, set their brightness, white colour temperature or colour, optionally with a transition. The group is given by id or name, as listed by list_groups, or `all` for every light. The top-level settings of the result are what was requested; `state` is what each light shows afterwards, final only if `state_settled` is true.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    async fn set_group(
        &self,
        Parameters(params): Parameters<groups::SetGroupParams>,
    ) -> Result<Json<groups::SetGroupResult>, String> {
        let change = params.validate()?;
        self.with_client(|client| {
            let change = change.clone();
            async move { groups::apply(&client, &change).await }
        })
        .await
        .map(Json)
    }
}

#[tool_handler]
impl ServerHandler for HueServer {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().build())
            .with_server_info(Implementation::new(
                env!("CARGO_PKG_NAME"),
                env!("CARGO_PKG_VERSION"),
            ))
            .with_instructions(
                "Controls a Philips Hue bridge on the local network. Call list_lights to see the lights and set_light to change one; call list_groups to see rooms and zones and set_group to change all their lights at once (`all` for the whole home). If a call fails to reach the bridge, bridge_status explains why.",
            )
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Mutex as StdMutex,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use super::*;
    use crate::hue::{
        ClientOptions,
        lights::{Dimming, LightUpdate, OnState},
        testing::{
            AfterUpdate, DESK_LAMP, EVENING_ZONE_LIGHTS, HALLWAY, HOME, HOME_LIGHTS, LIVING_ROOM,
            LIVING_ROOM_LIGHTS, VALID_KEY, closed_port_url, fake_bridge, fake_bridge_with,
            received_updates, stoppable_fake_bridge,
        },
    };
    use groups::{GroupKind, SetGroupParams};
    use lights::SetLightParams;
    use serde_json::json;

    fn options() -> ClientOptions {
        ClientOptions {
            connect_timeout: Duration::from_millis(300),
            request_timeout: Duration::from_millis(1500),
        }
    }

    fn server(base_url: &str, key: Option<&str>) -> HueServer {
        let client = HueClient::new(base_url, key.map(AppKey::new), None, options()).unwrap();
        HueServer::configured("bridge.test", client)
    }

    /// A discovery double: answers each search with the next result, records the
    /// expected ids it was asked for, and talks to found hosts over plain HTTP.
    struct FakeDiscovery {
        results: Arc<StdMutex<Vec<Result<DiscoveredBridge, DiscoveryError>>>>,
        searches: Arc<AtomicUsize>,
        asked_ids: Arc<StdMutex<Vec<Option<String>>>>,
    }

    impl FakeDiscovery {
        fn new(results: Vec<Result<DiscoveredBridge, DiscoveryError>>) -> Self {
            Self {
                results: Arc::new(StdMutex::new(results)),
                searches: Arc::default(),
                asked_ids: Arc::default(),
            }
        }

        fn server(&self, config: &Config) -> HueServer {
            let (results, searches, asked) = (
                self.results.clone(),
                self.searches.clone(),
                self.asked_ids.clone(),
            );
            let find: FindFn = Arc::new(move |expected: Option<String>| {
                searches.fetch_add(1, Ordering::SeqCst);
                asked.lock().unwrap().push(expected.clone());
                let mut results = results.lock().unwrap();
                let next = if results.len() > 1 {
                    results.remove(0)
                } else {
                    results[0].clone()
                };
                // Like the real search: an expected id filters what was found.
                let next =
                    next.and_then(|found| discovery::select(vec![found], expected.as_deref()));
                Box::pin(async move {
                    // Leaves time for concurrent callers to overlap.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    next
                })
            });
            let connect: ConnectFn = Arc::new(|found: &DiscoveredBridge, app_key| {
                HueClient::new(format!("http://{}", found.host), app_key, None, options())
            });
            HueServer::discovered(config, find, connect)
        }

        fn searches(&self) -> usize {
            self.searches.load(Ordering::SeqCst)
        }
    }

    fn found(host: &str) -> Result<DiscoveredBridge, DiscoveryError> {
        found_with_id("ecb5fafffe13af9c", host)
    }

    fn found_with_id(id: &str, host: &str) -> Result<DiscoveredBridge, DiscoveryError> {
        Ok(DiscoveredBridge {
            bridge_id: id.to_owned(),
            host: host.to_owned(),
        })
    }

    fn host_of(url: &str) -> &str {
        url.trim_start_matches("http://")
    }

    fn with_key() -> Config {
        Config {
            app_key: Some(AppKey::new(VALID_KEY)),
            ..Config::default()
        }
    }

    #[test]
    fn exposes_tools() {
        let mut names: Vec<_> = HueServer::tool_router()
            .list_all()
            .into_iter()
            .map(|tool| tool.name.to_string())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [
                "bridge_status",
                "list_groups",
                "list_lights",
                "ping",
                "set_group",
                "set_light"
            ]
        );
    }

    #[test]
    fn ping_returns_pong() {
        assert_eq!(server("http://bridge.test", None).ping(), "pong");
    }

    #[tokio::test]
    async fn status_with_valid_key() {
        let bridge = fake_bridge().await;
        let status = server(&bridge.uri(), Some(VALID_KEY)).status().await;

        assert!(status.reachable && status.key_configured && status.authenticated);
        assert_eq!(status.address.as_deref(), Some("bridge.test"));
        assert_eq!(status.address_source, Some(AddressSource::Configured));
        let details = status.bridge.unwrap();
        assert_eq!(details.name, "Hue Bridge");
        assert_eq!(details.model_id, "BSB002");
        assert_eq!(details.bridge_id, "ECB5FAFFFE13AF9C");
        assert_eq!(details.software_version, "1978545030");
    }

    #[tokio::test]
    async fn status_without_key() {
        let bridge = fake_bridge().await;
        let status = server(&bridge.uri(), None).status().await;

        assert!(status.reachable);
        assert!(!status.key_configured && !status.authenticated);
        assert!(status.bridge.is_some());
        assert!(status.message.contains(APP_KEY_ENV), "{}", status.message);
    }

    #[tokio::test]
    async fn status_with_rejected_key() {
        let bridge = fake_bridge().await;
        let status = server(&bridge.uri(), Some("wrong-key")).status().await;

        assert!(status.reachable && status.key_configured);
        assert!(!status.authenticated);
        assert!(status.message.contains("rejected"), "{}", status.message);
        assert!(!status.message.contains("wrong-key"));
    }

    #[tokio::test]
    async fn status_with_unreachable_bridge() {
        let status = server(&closed_port_url(), Some(VALID_KEY)).status().await;

        assert!(!status.reachable && !status.authenticated);
        assert!(status.bridge.is_none());
        assert!(
            status.message.contains("Cannot connect"),
            "{}",
            status.message
        );
    }

    #[tokio::test]
    async fn status_never_contains_the_key() {
        let bridge = fake_bridge().await;
        let status = server(&bridge.uri(), Some(VALID_KEY)).status().await;
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains(VALID_KEY), "{json}");
    }

    #[tokio::test]
    async fn discovered_bridge_is_used_when_no_address_is_configured() {
        let bridge = fake_bridge().await;
        let discovery = FakeDiscovery::new(vec![found(host_of(&bridge.uri()))]);
        let status = discovery.server(&with_key()).status().await;

        assert!(
            status.reachable && status.authenticated,
            "{}",
            status.message
        );
        assert_eq!(status.address_source, Some(AddressSource::Discovered));
        assert_eq!(status.address.as_deref(), Some(host_of(&bridge.uri())));
    }

    #[tokio::test]
    async fn discovered_address_is_remembered_across_calls_and_clones() {
        let bridge = fake_bridge().await;
        let discovery = FakeDiscovery::new(vec![found(host_of(&bridge.uri()))]);
        let server = discovery.server(&with_key());

        assert!(server.status().await.reachable);
        // Each MCP session gets a clone of the server: they share the address.
        assert!(server.clone().status().await.reachable);
        assert_eq!(discovery.searches(), 1);
    }

    #[tokio::test]
    async fn searches_again_when_the_remembered_bridge_stops_answering() {
        let bridge = fake_bridge().await;
        let stale = closed_port_url();
        let discovery =
            FakeDiscovery::new(vec![found(host_of(&stale)), found(host_of(&bridge.uri()))]);
        let status = discovery.server(&with_key()).status().await;

        assert!(
            status.reachable && status.authenticated,
            "{}",
            status.message
        );
        assert_eq!(status.address.as_deref(), Some(host_of(&bridge.uri())));
        assert_eq!(discovery.searches(), 2);
    }

    #[tokio::test]
    async fn reports_when_no_bridge_is_found() {
        let discovery = FakeDiscovery::new(vec![Err(DiscoveryError::NotFound)]);
        let status = discovery.server(&with_key()).status().await;

        assert!(!status.reachable && !status.authenticated);
        assert!(status.key_configured);
        assert_eq!(status.address, None);
        assert!(
            status.message.contains(BRIDGE_HOST_ENV),
            "{}",
            status.message
        );
    }

    #[tokio::test]
    async fn failed_searches_are_not_remembered() {
        let bridge = fake_bridge().await;
        let discovery = FakeDiscovery::new(vec![
            Err(DiscoveryError::NotFound),
            found(host_of(&bridge.uri())),
        ]);
        let server = discovery.server(&with_key());

        assert!(!server.status().await.reachable);
        assert!(server.status().await.reachable);
    }

    #[tokio::test]
    async fn lists_bridges_when_several_are_found() {
        let bridges = vec![
            DiscoveredBridge {
                bridge_id: "abc".to_owned(),
                host: "192.168.1.7".to_owned(),
            },
            DiscoveredBridge {
                bridge_id: "def".to_owned(),
                host: "192.168.1.8".to_owned(),
            },
        ];
        let discovery = FakeDiscovery::new(vec![Err(DiscoveryError::Ambiguous(bridges))]);
        let status = discovery.server(&with_key()).status().await;

        assert!(!status.reachable);
        for expected in ["abc at 192.168.1.7", "def at 192.168.1.8", BRIDGE_ID_ENV] {
            assert!(status.message.contains(expected), "{}", status.message);
        }
    }

    #[tokio::test]
    async fn search_looks_for_the_configured_bridge_id() {
        let discovery = FakeDiscovery::new(vec![Err(DiscoveryError::NotFound)]);
        let config = Config {
            bridge_id: Some("ecb5fafffe13af9c".to_owned()),
            ..with_key()
        };
        discovery.server(&config).status().await;

        assert_eq!(
            *discovery.asked_ids.lock().unwrap(),
            [Some("ecb5fafffe13af9c".to_owned())]
        );
    }

    #[tokio::test]
    async fn never_switches_to_another_bridge_once_one_accepted_the_key() {
        let first = fake_bridge().await;
        let other = fake_bridge().await;
        let discovery = FakeDiscovery::new(vec![
            found_with_id("aaaa", host_of(&first.uri())),
            found_with_id("bbbb", host_of(&other.uri())),
        ]);
        let server = discovery.server(&with_key());
        assert!(server.status().await.authenticated);

        first.reset().await; // the bridge that accepted the key stops answering
        let status = server.status().await;

        assert!(!status.reachable && !status.authenticated);
        assert!(
            status.message.contains("(aaaa) no longer answers")
                && status.message.contains("does not send the application key"),
            "{}",
            status.message
        );
        assert_eq!(
            *discovery.asked_ids.lock().unwrap(),
            [None, Some("aaaa".to_owned())]
        );
        assert!(other.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn keeps_the_pinned_id_across_failed_searches() {
        let first = fake_bridge().await;
        let other = fake_bridge().await;
        let discovery = FakeDiscovery::new(vec![
            found_with_id("aaaa", host_of(&first.uri())),
            Err(DiscoveryError::NotFound),
            found_with_id("bbbb", host_of(&other.uri())),
        ]);
        let server = discovery.server(&with_key());
        assert!(server.status().await.authenticated);

        first.reset().await;
        assert!(!server.status().await.reachable); // search finds nothing
        assert!(!server.status().await.reachable); // search finds another bridge

        assert_eq!(
            discovery
                .asked_ids
                .lock()
                .unwrap()
                .last()
                .unwrap()
                .as_deref(),
            Some("aaaa")
        );
        assert!(other.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn does_not_pin_a_bridge_that_rejected_the_key() {
        let first = fake_bridge().await;
        let other = fake_bridge().await;
        let discovery = FakeDiscovery::new(vec![
            found_with_id("aaaa", host_of(&first.uri())),
            found_with_id("bbbb", host_of(&other.uri())),
        ]);
        let config = Config {
            app_key: Some(AppKey::new("wrong-key")),
            ..Config::default()
        };
        let server = discovery.server(&config);
        assert!(!server.status().await.authenticated);

        first.reset().await;
        let status = server.status().await;

        assert!(status.reachable, "{}", status.message);
        assert_eq!(status.address.as_deref(), Some(host_of(&other.uri())));
        assert_eq!(*discovery.asked_ids.lock().unwrap(), [None, None]);
    }

    #[tokio::test]
    async fn concurrent_refreshes_share_one_search() {
        let bridge = fake_bridge().await;
        let stale = closed_port_url();
        let discovery =
            FakeDiscovery::new(vec![found(host_of(&stale)), found(host_of(&bridge.uri()))]);
        let server = discovery.server(&with_key());
        let other_session = server.clone();

        let (first, second) = tokio::join!(server.status(), other_session.status());

        assert!(first.reachable && second.reachable);
        // One search for the first address, one to replace it: not one per caller.
        assert_eq!(discovery.searches(), 2);
    }

    fn set(light: &str) -> SetLightParams {
        SetLightParams {
            light: light.to_owned(),
            on: None,
            brightness: None,
            color_temperature_kelvin: None,
            color: None,
            transition_ms: None,
        }
    }

    async fn set_light(
        server: &HueServer,
        params: SetLightParams,
    ) -> Result<lights::SetLightResult, String> {
        server
            .set_light(Parameters(params))
            .await
            .map(|Json(result)| result)
    }

    #[tokio::test]
    async fn lists_lights_sorted_by_name() {
        let bridge = fake_bridge().await;
        let list = server(&bridge.uri(), Some(VALID_KEY))
            .list_lights()
            .await
            .map(|Json(list)| list)
            .unwrap();
        let names: Vec<_> = list.lights.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(names, ["Desk lamp", "Hallway", "Plug"]);
    }

    #[tokio::test]
    async fn list_lights_explains_a_missing_key() {
        let bridge = fake_bridge().await;
        let err = server(&bridge.uri(), None)
            .list_lights()
            .await
            .map(|Json(list)| list)
            .unwrap_err();
        assert!(err.contains(APP_KEY_ENV), "{err}");
    }

    #[tokio::test]
    async fn list_lights_points_to_bridge_status_when_unreachable() {
        let err = server(&closed_port_url(), Some(VALID_KEY))
            .list_lights()
            .await
            .map(|Json(list)| list)
            .unwrap_err();
        assert!(
            err.contains("bridge.test") && err.contains("bridge_status"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn tool_errors_never_contain_the_key() {
        let bridge = fake_bridge().await;
        let secret = "super-secret-key";
        let server = server(&bridge.uri(), Some(secret));
        let err = server
            .list_lights()
            .await
            .map(|Json(list)| list)
            .unwrap_err();
        let err2 = set_light(
            &server,
            SetLightParams {
                on: Some(true),
                ..set("Hallway")
            },
        )
        .await
        .unwrap_err();
        assert!(!format!("{err} {err2}").contains(secret));
    }

    #[tokio::test]
    async fn setting_brightness_by_name_turns_the_light_on() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let result = set_light(
            &server,
            SetLightParams {
                brightness: Some(30.0),
                ..set("hallway")
            },
        )
        .await
        .unwrap();

        assert_eq!((result.id.as_str(), result.on), (HALLWAY, Some(true)));
        assert_eq!(
            received_updates(&bridge).await,
            [(
                HALLWAY.to_owned(),
                json!({"on": {"on": true}, "dimming": {"brightness": 30.0}})
            )]
        );
    }

    #[tokio::test]
    async fn turning_off_sends_only_that() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        set_light(
            &server,
            SetLightParams {
                on: Some(false),
                transition_ms: Some(2000),
                ..set(DESK_LAMP)
            },
        )
        .await
        .unwrap();
        assert_eq!(
            received_updates(&bridge).await,
            [(
                DESK_LAMP.to_owned(),
                json!({"on": {"on": false}, "dynamics": {"duration": 2000}})
            )]
        );
    }

    #[tokio::test]
    async fn colour_temperature_is_clamped_to_the_light_range() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let result = set_light(
            &server,
            SetLightParams {
                color_temperature_kelvin: Some(1500),
                ..set("Hallway")
            },
        )
        .await
        .unwrap();

        // Hallway goes down to 454 mirek, about 2203 K.
        assert_eq!(result.color_temperature_kelvin, Some(2203));
        assert_eq!(
            received_updates(&bridge).await,
            [(
                HALLWAY.to_owned(),
                json!({"on": {"on": true}, "color_temperature": {"mirek": 454}})
            )]
        );
    }

    #[tokio::test]
    async fn sets_a_colour() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        set_light(
            &server,
            SetLightParams {
                color: Some("#0000FF".to_owned()),
                ..set("Desk lamp")
            },
        )
        .await
        .unwrap();
        assert_eq!(
            received_updates(&bridge).await,
            [(
                DESK_LAMP.to_owned(),
                json!({"on": {"on": true}, "color": {"xy": {"x": 0.1355, "y": 0.0399}}})
            )]
        );
    }

    #[tokio::test]
    async fn refuses_what_a_light_cannot_do_without_calling_put() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let cases = [
            (
                SetLightParams {
                    color: Some("#FF0000".to_owned()),
                    ..set("Hallway")
                },
                "color_temperature_kelvin",
            ),
            (
                SetLightParams {
                    brightness: Some(50.0),
                    ..set("Plug")
                },
                "cannot be dimmed",
            ),
            (
                SetLightParams {
                    color_temperature_kelvin: Some(2700),
                    ..set("Plug")
                },
                "no adjustable",
            ),
            (
                SetLightParams {
                    on: Some(true),
                    ..set("Kitchen")
                },
                "No light is named",
            ),
            (set("Hallway"), "Nothing to change"),
        ];
        for (params, expected) in cases {
            let err = set_light(&server, params.clone()).await.unwrap_err();
            assert!(err.contains(expected), "{params:?}: {err}");
        }
        assert!(received_updates(&bridge).await.is_empty());
    }

    fn group(name: &str) -> SetGroupParams {
        SetGroupParams {
            group: name.to_owned(),
            on: None,
            brightness: None,
            color_temperature_kelvin: None,
            color: None,
            transition_ms: None,
        }
    }

    async fn set_group(
        server: &HueServer,
        params: SetGroupParams,
    ) -> Result<groups::SetGroupResult, String> {
        server
            .set_group(Parameters(params))
            .await
            .map(|Json(result)| result)
    }

    #[tokio::test]
    async fn lists_the_home_then_rooms_and_zones() {
        let bridge = fake_bridge().await;
        let list = server(&bridge.uri(), Some(VALID_KEY))
            .list_groups()
            .await
            .map(|Json(list)| list)
            .unwrap();
        let summary: Vec<_> = list
            .groups
            .iter()
            .map(|g| (g.name.as_str(), g.kind, g.lights.join(", ")))
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "All lights",
                    GroupKind::Home,
                    "Desk lamp, Hallway, Plug".to_owned()
                ),
                ("Living room", GroupKind::Room, "Desk lamp, Plug".to_owned()),
                ("Soirée", GroupKind::Zone, "Desk lamp, Hallway".to_owned()),
            ]
        );
        assert_eq!(list.groups[0].id, HOME);
        assert!(list.groups[1].on);
        assert_eq!(list.groups[1].brightness, Some(79.8));
    }

    #[tokio::test]
    async fn turns_everything_off_with_all() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let result = set_group(
            &server,
            SetGroupParams {
                on: Some(false),
                ..group("all")
            },
        )
        .await
        .unwrap();
        assert_eq!(
            (result.name.as_str(), result.on),
            ("All lights", Some(false))
        );
        assert!(result.lights_partly_changed.is_empty());
        assert_eq!(
            received_updates(&bridge).await,
            [(HOME_LIGHTS.to_owned(), json!({"on": {"on": false}}))]
        );
    }

    #[tokio::test]
    async fn colours_a_room_and_reports_lights_that_cannot_follow() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let result = set_group(
            &server,
            SetGroupParams {
                color: Some("#0000FF".to_owned()),
                brightness: Some(40.0),
                ..group("living ROOM")
            },
        )
        .await
        .unwrap();
        assert_eq!(result.id, LIVING_ROOM);
        assert_eq!(result.lights_partly_changed, ["Plug"]);
        assert_eq!(
            received_updates(&bridge).await,
            [(
                LIVING_ROOM_LIGHTS.to_owned(),
                json!({
                    "on": {"on": true},
                    "dimming": {"brightness": 40.0},
                    "color": {"xy": {"x": 0.1355, "y": 0.0399}}
                })
            )]
        );
    }

    #[tokio::test]
    async fn group_colour_temperature_is_clamped_to_the_widest_range() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        // Desk lamp goes down to 500 mirek (2000 K), Hallway only to 454.
        let result = set_group(
            &server,
            SetGroupParams {
                color_temperature_kelvin: Some(1500),
                ..group("soiree")
            },
        )
        .await
        .unwrap();
        assert_eq!(result.color_temperature_kelvin, Some(2000));
        assert_eq!(
            received_updates(&bridge).await,
            [(
                EVENING_ZONE_LIGHTS.to_owned(),
                json!({"on": {"on": true}, "color_temperature": {"mirek": 500}})
            )]
        );
    }

    #[tokio::test]
    async fn refuses_what_no_light_of_the_group_can_do() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let cases = [
            (
                SetGroupParams {
                    on: Some(true),
                    ..group("Kitchen")
                },
                "No room or zone is named",
            ),
            (group("all"), "Nothing to change"),
        ];
        for (params, expected) in cases {
            let err = set_group(&server, params.clone()).await.unwrap_err();
            assert!(err.contains(expected), "{params:?}: {err}");
        }
        assert!(received_updates(&bridge).await.is_empty());
    }

    #[tokio::test]
    async fn set_light_reports_the_state_read_back() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let result = set_light(
            &server,
            SetLightParams {
                brightness: Some(60.0),
                ..set("Hallway")
            },
        )
        .await
        .unwrap();

        assert_eq!(result.brightness, Some(60.0));
        assert!(result.state_settled);
        let state = result.state.unwrap();
        assert!(state.on);
        // The bridge stores brightness in steps.
        assert_eq!(state.brightness, Some(60.1));
        assert_eq!(state.color_temperature_kelvin, Some(2732));
    }

    #[tokio::test]
    async fn set_light_on_a_plug_has_no_brightness() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let result = set_light(
            &server,
            SetLightParams {
                on: Some(true),
                ..set("Plug")
            },
        )
        .await
        .unwrap();
        assert!(result.state_settled);
        let state = result.state.unwrap();
        assert_eq!((state.on, state.brightness), (true, None));
        assert!(state.color_xy.is_none() && state.color_temperature_kelvin.is_none());
    }

    #[tokio::test]
    async fn an_outdated_state_is_read_again() {
        let bridge = fake_bridge_with(AfterUpdate {
            delay: Duration::from_millis(800),
            ..AfterUpdate::default()
        })
        .await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let result = set_light(
            &server,
            SetLightParams {
                on: Some(false),
                ..set("Desk lamp")
            },
        )
        .await
        .unwrap();
        assert!(result.state_settled);
        assert!(!result.state.unwrap().on);
    }

    #[tokio::test]
    async fn an_outdated_brightness_is_read_again_on_a_light_kept_off() {
        let bridge = fake_bridge_with(AfterUpdate {
            delay: Duration::from_millis(900),
            ..AfterUpdate::default()
        })
        .await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        // Hallway is already off, at 50 %.
        let result = set_light(
            &server,
            SetLightParams {
                on: Some(false),
                brightness: Some(60.0),
                ..set("Hallway")
            },
        )
        .await
        .unwrap();
        assert!(result.state_settled);
        let state = result.state.unwrap();
        assert_eq!((state.on, state.brightness), (false, Some(60.1)));
    }

    #[tokio::test]
    async fn lights_outside_the_group_do_not_keep_it_from_settling() {
        let bridge = fake_bridge().await;
        let client = HueClient::new(
            bridge.uri(),
            Some(AppKey::new(VALID_KEY)),
            None,
            ClientOptions::default(),
        )
        .unwrap();
        let other_light = tokio::spawn(async move {
            for step in 0..=i32::MAX {
                let update = LightUpdate {
                    on: Some(OnState { on: true }),
                    dimming: Some(Dimming {
                        brightness: f64::from(step % 100),
                    }),
                    ..LightUpdate::default()
                };
                client.update_light(HALLWAY, &update).await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        let result = set_group(
            &server(&bridge.uri(), Some(VALID_KEY)),
            SetGroupParams {
                on: Some(true),
                ..group("Living room")
            },
        )
        .await
        .unwrap();
        other_light.abort();
        assert!(result.state_settled);
    }

    #[tokio::test]
    async fn a_long_transition_is_reported_as_not_settled() {
        let bridge = fake_bridge_with(AfterUpdate {
            delay: Duration::from_secs(10),
            ..AfterUpdate::default()
        })
        .await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let started = std::time::Instant::now();
        let result = set_light(
            &server,
            SetLightParams {
                brightness: Some(10.0),
                transition_ms: Some(10_000),
                ..set("Desk lamp")
            },
        )
        .await
        .unwrap();
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!result.state_settled);
        assert_eq!(result.state.unwrap().brightness, Some(79.8));
    }

    #[tokio::test]
    async fn a_failed_read_back_does_not_fail_the_change() {
        let bridge = fake_bridge_with(AfterUpdate {
            reads_fail: true,
            ..AfterUpdate::default()
        })
        .await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let light = set_light(
            &server,
            SetLightParams {
                on: Some(true),
                ..set("Plug")
            },
        )
        .await
        .unwrap();
        assert_eq!((light.on, light.state), (Some(true), None));
        assert!(!light.state_settled);
        // Sent once: a failed read must not repeat the change.
        assert_eq!(received_updates(&bridge).await.len(), 1);
    }

    #[tokio::test]
    async fn turning_a_mixed_group_on_reports_each_light() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let result = set_group(
            &server,
            SetGroupParams {
                on: Some(true),
                ..group("all")
            },
        )
        .await
        .unwrap();

        // Only `on` was requested.
        assert_eq!((result.on, result.brightness), (Some(true), None));
        assert!(result.color_xy.is_none() && result.color_temperature_kelvin.is_none());
        assert!(result.state_settled);
        let state = result.state.unwrap();
        assert!(state.on);
        // Average of 79.84 and 50: the plug cannot dim.
        assert_eq!(state.brightness, Some(64.9));
        let lights: Vec<_> = state
            .lights
            .iter()
            .map(|l| (l.name.as_str(), l.on, l.brightness, l.color_name.as_deref()))
            .collect();
        assert_eq!(
            lights,
            [
                ("Desk lamp", true, Some(79.8), Some("light pink")),
                ("Hallway", true, Some(50.0), Some("warm white")),
                ("Plug", true, None, None),
            ]
        );
    }

    #[tokio::test]
    async fn a_group_with_a_plug_settles_at_the_requested_brightness() {
        let bridge = fake_bridge().await;
        let server = server(&bridge.uri(), Some(VALID_KEY));
        let result = set_group(
            &server,
            SetGroupParams {
                brightness: Some(60.0),
                ..group("Living room")
            },
        )
        .await
        .unwrap();
        assert_eq!(result.lights_partly_changed, ["Plug"]);
        assert!(result.state_settled);
        assert_eq!(result.state.unwrap().brightness, Some(60.1));
    }

    #[tokio::test]
    async fn tools_search_again_when_the_discovered_bridge_moved() {
        let bridge = fake_bridge().await;
        let stale = closed_port_url();
        let discovery =
            FakeDiscovery::new(vec![found(host_of(&stale)), found(host_of(&bridge.uri()))]);
        let server = discovery.server(&with_key());

        set_light(
            &server,
            SetLightParams {
                on: Some(true),
                ..set("Plug")
            },
        )
        .await
        .unwrap();

        assert_eq!(discovery.searches(), 2);
        assert_eq!(received_updates(&bridge).await.len(), 1);
    }

    #[tokio::test]
    async fn tools_pin_the_bridge_that_served_them() {
        let first = stoppable_fake_bridge().await;
        let other = fake_bridge().await;
        let discovery = FakeDiscovery::new(vec![
            found_with_id("aaaa", host_of(&first.uri())),
            found_with_id("bbbb", host_of(&other.uri())),
        ]);
        let server = discovery.server(&with_key());
        server.list_lights().await.map(|Json(list)| list).unwrap();

        drop(first); // the bridge that served the tools goes away
        let err = server
            .list_lights()
            .await
            .map(|Json(list)| list)
            .unwrap_err();

        assert!(err.contains("(aaaa) no longer answers"), "{err}");
        assert!(other.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_tool_still_pins_the_bridge_that_accepted_the_key() {
        let first = stoppable_fake_bridge().await;
        let other = fake_bridge().await;
        let discovery = FakeDiscovery::new(vec![
            found_with_id("aaaa", host_of(&first.uri())),
            found_with_id("bbbb", host_of(&other.uri())),
        ]);
        let server = discovery.server(&with_key());
        // The lights are read with the key, then the change is refused.
        let err = set_light(
            &server,
            SetLightParams {
                brightness: Some(50.0),
                ..set("Plug")
            },
        )
        .await
        .unwrap_err();
        assert!(err.contains("cannot be dimmed"), "{err}");

        drop(first);
        let err = server
            .list_lights()
            .await
            .map(|Json(list)| list)
            .unwrap_err();

        assert!(err.contains("(aaaa) no longer answers"), "{err}");
        assert!(other.received_requests().await.unwrap().is_empty());
    }
}
