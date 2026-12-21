//! Rooms, zones and the whole home of the CLIP v2 API, with the grouped lights
//! that control each of them at once.

use serde::Deserialize;

use super::{
    HueClient, HueError,
    lights::{Dimming, LightUpdate, Metadata, OnState},
};

const ROOM: &str = "room";
const ZONE: &str = "zone";
const BRIDGE_HOME: &str = "bridge_home";
const DEVICE: &str = "device";
const GROUPED_LIGHT: &str = "grouped_light";

/// A link to another resource.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ResourceRef {
    pub rid: String,
    pub rtype: String,
}

/// A room or a zone. Rooms hold devices, zones hold lights.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Area {
    pub id: String,
    pub metadata: Metadata,
    #[serde(default)]
    pub children: Vec<ResourceRef>,
    #[serde(default)]
    pub services: Vec<ResourceRef>,
}

/// Every room and device of the bridge, as one group.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct BridgeHome {
    pub id: String,
    #[serde(default)]
    pub children: Vec<ResourceRef>,
    #[serde(default)]
    pub services: Vec<ResourceRef>,
}

/// A physical device, offering services such as a light.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Device {
    pub id: String,
    #[serde(default)]
    pub services: Vec<ResourceRef>,
}

/// The combined state of the lights of a group.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct GroupedLight {
    pub id: String,
    /// On when at least one light of the group is on.
    pub on: Option<OnState>,
    /// Average brightness of the lights that are on.
    pub dimming: Option<Dimming>,
}

impl HueClient {
    pub async fn rooms(&self) -> Result<Vec<Area>, HueError> {
        self.get_resources(ROOM).await
    }

    pub async fn zones(&self) -> Result<Vec<Area>, HueError> {
        self.get_resources(ZONE).await
    }

    pub async fn bridge_homes(&self) -> Result<Vec<BridgeHome>, HueError> {
        self.get_resources(BRIDGE_HOME).await
    }

    pub async fn devices(&self) -> Result<Vec<Device>, HueError> {
        self.get_resources(DEVICE).await
    }

    pub async fn grouped_lights(&self) -> Result<Vec<GroupedLight>, HueError> {
        self.get_resources(GROUPED_LIGHT).await
    }

    /// Changes every light of a group at once; lights lacking a feature ignore it.
    pub async fn update_grouped_light(
        &self,
        id: &str,
        update: &LightUpdate,
    ) -> Result<(), HueError> {
        self.put_resource(GROUPED_LIGHT, id, update).await
    }
}

/// The id of the grouped light among `services`, if any.
pub fn grouped_light_of(services: &[ResourceRef]) -> Option<&str> {
    services
        .iter()
        .find(|service| service.rtype == GROUPED_LIGHT)
        .map(|service| service.rid.as_str())
}

/// The ids of the lights under `children`: lights listed directly, and the
/// lights of listed devices (rooms hold devices). Rooms listed by the home are
/// followed too. Order is kept and duplicates removed.
pub fn light_ids(children: &[ResourceRef], rooms: &[Area], devices: &[Device]) -> Vec<String> {
    let mut ids: Vec<String> = Vec::new();
    let mut push = |id: &str| {
        if !ids.iter().any(|known| known == id) {
            ids.push(id.to_owned());
        }
    };
    let device_lights = |device_id: &str, push: &mut dyn FnMut(&str)| {
        if let Some(device) = devices.iter().find(|device| device.id == device_id) {
            device
                .services
                .iter()
                .filter(|service| service.rtype == "light")
                .for_each(|service| push(&service.rid));
        }
    };
    for child in children {
        match child.rtype.as_str() {
            "light" => push(&child.rid),
            DEVICE => device_lights(&child.rid, &mut push),
            ROOM => {
                if let Some(room) = rooms.iter().find(|room| room.id == child.rid) {
                    room.children
                        .iter()
                        .filter(|grandchild| grandchild.rtype == DEVICE)
                        .for_each(|grandchild| device_lights(&grandchild.rid, &mut push));
                }
            }
            _ => {}
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    fn link(rtype: &str, rid: &str) -> ResourceRef {
        ResourceRef {
            rid: rid.to_owned(),
            rtype: rtype.to_owned(),
        }
    }

    fn device(id: &str, lights: &[&str]) -> Device {
        Device {
            id: id.to_owned(),
            services: lights.iter().map(|light| link("light", light)).collect(),
        }
    }

    #[test]
    fn finds_lights_through_devices_and_rooms() {
        let devices = [device("d1", &["l1"]), device("d2", &["l2", "l3"])];
        let rooms = [Area {
            id: "r1".to_owned(),
            metadata: Metadata {
                name: "Kitchen".to_owned(),
            },
            children: vec![link(DEVICE, "d2")],
            services: vec![],
        }];
        let children = [
            link(ROOM, "r1"),
            link(DEVICE, "d1"),
            link("light", "l3"),
            link(DEVICE, "unknown"),
        ];
        assert_eq!(light_ids(&children, &rooms, &devices), ["l2", "l3", "l1"]);
    }

    #[test]
    fn finds_the_grouped_light_service() {
        let services = [link("light_level", "x"), link(GROUPED_LIGHT, "g1")];
        assert_eq!(grouped_light_of(&services), Some("g1"));
        assert_eq!(grouped_light_of(&[]), None);
    }
}
