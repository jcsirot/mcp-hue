//! A fake Hue bridge for tests, answering like the real one over plain HTTP.

use wiremock::{
    Mock, MockServer, Request, ResponseTemplate,
    matchers::{header, method, path, path_regex},
};

/// The only application key the fake bridge accepts.
pub const VALID_KEY: &str = "valid-test-key";

/// Ids of the lights of the fake bridge.
pub const DESK_LAMP: &str = "3f1c2a8e-5b4d-4c1e-9a7f-0d2b6e8c4a11";
pub const HALLWAY: &str = "7a9e4b2c-1d3f-4e5a-8b6c-2f4d6a8c0e22";
pub const PLUG: &str = "c2e4a6b8-0d1f-4a3c-9e5b-7d9f1b3d5f33";

const CONFIG_BODY: &str = r#"{"name":"Hue Bridge","datastoreversion":"198","swversion":"1978545030","apiversion":"1.78.0","mac":"ec:b5:fa:13:af:9c","bridgeid":"ECB5FAFFFE13AF9C","factorynew":false,"replacesbridgeid":null,"modelid":"BSB002","starterkitid":""}"#;

/// Three lights as a real bridge describes them: a colour lamp, a white
/// ambiance bulb (currently off) and an on/off plug.
pub const LIGHTS_BODY: &str = r#"{"errors":[],"data":[
  {"id":"3f1c2a8e-5b4d-4c1e-9a7f-0d2b6e8c4a11","type":"light","metadata":{"name":"Desk lamp","archetype":"table_shade"},
   "on":{"on":true},"dimming":{"brightness":79.84,"min_dim_level":0.2},
   "color_temperature":{"mirek":null,"mirek_valid":false,"mirek_schema":{"mirek_minimum":153,"mirek_maximum":500}},
   "color":{"xy":{"x":0.4605,"y":0.2255},"gamut":{"red":{"x":0.6915,"y":0.3083},"green":{"x":0.17,"y":0.7},"blue":{"x":0.1532,"y":0.0475}},"gamut_type":"C"},
   "dynamics":{"status":"none","speed":0.0},"mode":"normal"},
  {"id":"7a9e4b2c-1d3f-4e5a-8b6c-2f4d6a8c0e22","type":"light","metadata":{"name":"Hallway","archetype":"sultan_bulb"},
   "on":{"on":false},"dimming":{"brightness":50.0,"min_dim_level":2.0},
   "color_temperature":{"mirek":366,"mirek_valid":true,"mirek_schema":{"mirek_minimum":153,"mirek_maximum":454}},
   "mode":"normal"},
  {"id":"c2e4a6b8-0d1f-4a3c-9e5b-7d9f1b3d5f33","type":"light","metadata":{"name":"Plug","archetype":"plug"},
   "on":{"on":false},"mode":"normal"}
]}"#;

/// Ids of the rooms, zones and home of the fake bridge, and of their grouped lights.
pub const LIVING_ROOM: &str = "a1000000-0000-4000-8000-000000000001";
pub const EVENING_ZONE: &str = "a2000000-0000-4000-8000-000000000002";
pub const HOME: &str = "a3000000-0000-4000-8000-000000000003";
pub const LIVING_ROOM_LIGHTS: &str = "b1000000-0000-4000-8000-000000000001";
pub const EVENING_ZONE_LIGHTS: &str = "b2000000-0000-4000-8000-000000000002";
pub const HOME_LIGHTS: &str = "b3000000-0000-4000-8000-000000000003";

/// One device per light. The hallway device is in no room.
const DEVICES_BODY: &str = r#"{"errors":[],"data":[
  {"id":"d1000000-0000-4000-8000-000000000001","type":"device","metadata":{"name":"Desk lamp"},
   "services":[{"rid":"3f1c2a8e-5b4d-4c1e-9a7f-0d2b6e8c4a11","rtype":"light"},{"rid":"e1000000-0000-4000-8000-000000000001","rtype":"zigbee_connectivity"}]},
  {"id":"d2000000-0000-4000-8000-000000000002","type":"device","metadata":{"name":"Hallway"},
   "services":[{"rid":"7a9e4b2c-1d3f-4e5a-8b6c-2f4d6a8c0e22","rtype":"light"}]},
  {"id":"d3000000-0000-4000-8000-000000000003","type":"device","metadata":{"name":"Plug"},
   "services":[{"rid":"c2e4a6b8-0d1f-4a3c-9e5b-7d9f1b3d5f33","rtype":"light"}]}
]}"#;

/// A room holding the desk lamp and the plug.
const ROOMS_BODY: &str = r#"{"errors":[],"data":[
  {"id":"a1000000-0000-4000-8000-000000000001","type":"room","metadata":{"name":"Living room","archetype":"living_room"},
   "children":[{"rid":"d1000000-0000-4000-8000-000000000001","rtype":"device"},{"rid":"d3000000-0000-4000-8000-000000000003","rtype":"device"}],
   "services":[{"rid":"b1000000-0000-4000-8000-000000000001","rtype":"grouped_light"}]}
]}"#;

/// A zone holding the desk lamp and the hallway.
const ZONES_BODY: &str = r#"{"errors":[],"data":[
  {"id":"a2000000-0000-4000-8000-000000000002","type":"zone","metadata":{"name":"Soirée","archetype":"other"},
   "children":[{"rid":"3f1c2a8e-5b4d-4c1e-9a7f-0d2b6e8c4a11","rtype":"light"},{"rid":"7a9e4b2c-1d3f-4e5a-8b6c-2f4d6a8c0e22","rtype":"light"}],
   "services":[{"rid":"b2000000-0000-4000-8000-000000000002","rtype":"grouped_light"}]}
]}"#;

const HOME_BODY: &str = r#"{"errors":[],"data":[
  {"id":"a3000000-0000-4000-8000-000000000003","type":"bridge_home",
   "children":[{"rid":"a1000000-0000-4000-8000-000000000001","rtype":"room"},{"rid":"d2000000-0000-4000-8000-000000000002","rtype":"device"}],
   "services":[{"rid":"b3000000-0000-4000-8000-000000000003","rtype":"grouped_light"}]}
]}"#;

const GROUPED_LIGHTS_BODY: &str = r#"{"errors":[],"data":[
  {"id":"b1000000-0000-4000-8000-000000000001","type":"grouped_light","on":{"on":true},"dimming":{"brightness":79.84}},
  {"id":"b2000000-0000-4000-8000-000000000002","type":"grouped_light","on":{"on":true},"dimming":{"brightness":79.84}},
  {"id":"b3000000-0000-4000-8000-000000000003","type":"grouped_light","on":{"on":true},"dimming":{"brightness":79.84}}
]}"#;

pub async fn fake_bridge() -> MockServer {
    let server = MockServer::start().await;
    mount_bridge(&server).await;
    server
}

/// A fake bridge outside wiremock's pool: dropping it really stops it.
pub async fn stoppable_fake_bridge() -> MockServer {
    let server = MockServer::builder().start().await;
    mount_bridge(&server).await;
    server
}

async fn mount_bridge(server: &MockServer) {
    Mock::given(method("GET"))
        .and(path("/api/0/config"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(CONFIG_BODY, "application/json"))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/clip/v2/resource/bridge"))
        .and(header("hue-application-key", VALID_KEY))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(r#"{"errors":[],"data":[]}"#, "application/json"),
        )
        .mount(server)
        .await;
    for (rtype, body) in [
        ("light", LIGHTS_BODY),
        ("device", DEVICES_BODY),
        ("room", ROOMS_BODY),
        ("zone", ZONES_BODY),
        ("bridge_home", HOME_BODY),
        ("grouped_light", GROUPED_LIGHTS_BODY),
    ] {
        Mock::given(method("GET"))
            .and(path(format!("/clip/v2/resource/{rtype}")))
            .and(header("hue-application-key", VALID_KEY))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .mount(server)
            .await;
    }
    Mock::given(method("PUT"))
        .and(path_regex(
            "^/clip/v2/resource/(light|grouped_light)/[0-9a-f-]+$",
        ))
        .and(header("hue-application-key", VALID_KEY))
        .respond_with(|request: &Request| {
            let mut segments = request.url.path().rsplit('/');
            let id = segments.next().unwrap_or_default();
            let rtype = segments.next().unwrap_or_default();
            ResponseTemplate::new(200).set_body_raw(
                format!(r#"{{"data":[{{"rid":"{id}","rtype":"{rtype}"}}],"errors":[]}}"#),
                "application/json",
            )
        })
        .mount(server)
        .await;
    // Like the real bridge: any other key gets a 403 with an HTML page. Lowest
    // priority, so that tests can mount their own answers for the valid key.
    Mock::given(path_regex("^/clip/v2/"))
        .respond_with(ResponseTemplate::new(403).set_body_string("<html>Oops</html>"))
        .with_priority(10)
        .mount(server)
        .await;
}

/// The bodies of the `PUT` requests the bridge received, as JSON.
pub async fn received_updates(server: &MockServer) -> Vec<(String, serde_json::Value)> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .into_iter()
        .filter(|request| request.method.as_str() == "PUT")
        .map(|request| {
            let id = request.url.path().rsplit('/').next().unwrap().to_owned();
            (id, serde_json::from_slice(&request.body).unwrap())
        })
        .collect()
}

/// A local address with nothing listening behind it.
pub fn closed_port_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    format!("http://{addr}")
}
