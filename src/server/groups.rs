//! The `list_groups` and `set_group` tools: rooms, zones and the whole home.

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};

use super::{
    ToolError,
    lights::{ColorXy, LightState, Settings, clamped_mirek},
    lookup::{self, Kind, name_key},
    readback::{follows, read_back},
};
use crate::hue::{
    HueClient,
    groups::{Area, grouped_light_of, light_ids},
    lights::{Light, mirek_to_kelvin},
};

/// Name given to the group of every light, which the Hue app does not name.
const HOME_NAME: &str = "All lights";
/// Short name accepted for the group of every light.
const HOME_ALIAS: &str = "all";

const GROUP: Kind = Kind {
    singular: "room or zone",
    plural: "rooms and zones",
    list_tool: "list_groups",
};

/// What kind of group it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GroupKind {
    /// A room of the Hue app. A light belongs to one room at most.
    Room,
    /// A zone of the Hue app: any set of lights, possibly across rooms.
    Zone,
    /// Every light of the bridge.
    Home,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct GroupList {
    /// The group of every light first, then rooms and zones sorted by name.
    pub groups: Vec<GroupState>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct GroupState {
    /// Identifier of the group, accepted by `set_group`.
    pub id: String,
    /// Name given in the Hue app (`All lights` for the group of every light).
    pub name: String,
    pub kind: GroupKind,
    /// Whether at least one light of the group is on.
    pub on: bool,
    /// Average brightness in percent, computed by the bridge from the lights that are
    /// on. Lights that are off are ignored, even if they remember a brightness. Null
    /// when no dimmable light is on, or if no light of the group can dim.
    pub brightness: Option<f64>,
    /// Names of the lights of the group, sorted.
    pub lights: Vec<String>,
}

/// A group, with what is needed to change it.
#[derive(Debug, Clone, PartialEq)]
struct Group {
    id: String,
    name: String,
    kind: GroupKind,
    /// Id of the grouped light controlling every light at once.
    grouped_light: Option<String>,
    light_ids: Vec<String>,
}

/// Everything about the groups of the bridge, read at once.
#[derive(Debug, Clone, PartialEq)]
struct Snapshot {
    groups: Vec<Group>,
    lights: Vec<Light>,
    grouped_lights: Vec<crate::hue::groups::GroupedLight>,
}

async fn snapshot(client: &HueClient) -> Result<Snapshot, ToolError> {
    let (rooms, zones, homes, devices, lights, grouped_lights) = tokio::try_join!(
        client.rooms(),
        client.zones(),
        client.bridge_homes(),
        client.devices(),
        client.lights(),
        client.grouped_lights(),
    )?;
    let area = |area: &Area, kind| Group {
        id: area.id.clone(),
        name: area.metadata.name.clone(),
        kind,
        grouped_light: grouped_light_of(&area.services).map(str::to_owned),
        light_ids: light_ids(&area.children, &rooms, &devices),
    };
    let mut areas: Vec<Group> = rooms
        .iter()
        .map(|room| area(room, GroupKind::Room))
        .chain(zones.iter().map(|zone| area(zone, GroupKind::Zone)))
        .collect();
    areas.sort_by_key(|group| name_key(&group.name));
    let groups = homes
        .iter()
        .map(|home| Group {
            id: home.id.clone(),
            name: HOME_NAME.to_owned(),
            kind: GroupKind::Home,
            grouped_light: grouped_light_of(&home.services).map(str::to_owned),
            light_ids: light_ids(&home.children, &rooms, &devices),
        })
        .chain(areas)
        .collect();
    Ok(Snapshot {
        groups,
        lights,
        grouped_lights,
    })
}

impl Snapshot {
    fn members(&self, group: &Group) -> Vec<&Light> {
        let mut members: Vec<&Light> = self
            .lights
            .iter()
            .filter(|light| group.light_ids.contains(&light.id))
            .collect();
        members.sort_by_key(|light| name_key(&light.metadata.name));
        members
    }

    fn state(&self, group: &Group) -> GroupState {
        let grouped = group
            .grouped_light
            .as_ref()
            .and_then(|id| self.grouped_lights.iter().find(|g| &g.id == id));
        let members = self.members(group);
        // With no dimmable light on, the bridge reports 0, which would read as
        // "on at the dimmest level".
        let dimmable_on = members
            .iter()
            .any(|light| light.on.on && light.dimming.is_some());
        GroupState {
            id: group.id.clone(),
            name: group.name.clone(),
            kind: group.kind,
            on: grouped.and_then(|g| g.on).is_some_and(|on| on.on),
            brightness: grouped
                .and_then(|g| g.dimming)
                .filter(|_| dimmable_on)
                .map(|dimming| (dimming.brightness * 10.0).round() / 10.0),
            lights: members
                .iter()
                .map(|light| light.metadata.name.clone())
                .collect(),
        }
    }

    /// Finds a group by id, or else by name. `all` and `All lights` name the
    /// group of every light only when no room or zone is called that, and an
    /// ambiguous room or zone name stays an error: it must never widen to the
    /// whole home.
    fn resolve(&self, wanted: &str) -> Result<&Group, ToolError> {
        if let Some(group) = self.groups.iter().find(|group| group.id == wanted) {
            return Ok(group);
        }
        let areas: Vec<&Group> = self
            .groups
            .iter()
            .filter(|group| group.kind != GroupKind::Home)
            .collect();
        let wanted_key = name_key(wanted);
        let names_an_area = areas.iter().any(|area| name_key(&area.name) == wanted_key);
        if names_an_area {
            return lookup::resolve(&areas, wanted, |area| &area.id, |area| &area.name, &GROUP)
                .copied();
        }
        if wanted_key == HOME_ALIAS || wanted_key == name_key(HOME_NAME) {
            return self
                .groups
                .iter()
                .find(|group| group.kind == GroupKind::Home)
                .ok_or_else(|| ToolError::Invalid("The bridge has no home group.".to_owned()));
        }
        // Nothing matches: this lists every name, `All lights` included.
        lookup::resolve(
            &self.groups,
            wanted,
            |group| &group.id,
            |group| &group.name,
            &GROUP,
        )
    }
}

pub async fn list(client: &HueClient) -> Result<GroupList, ToolError> {
    let snapshot = snapshot(client).await?;
    Ok(GroupList {
        groups: snapshot
            .groups
            .iter()
            .map(|group| snapshot.state(group))
            .collect(),
    })
}

#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
pub struct SetGroupParams {
    /// The group to change: its `id` from `list_groups`, the name of a room or zone
    /// (case and accents do not matter), or `all` for every light.
    pub group: String,
    /// `true` to turn the lights on, `false` to turn them off. When omitted, setting a
    /// brightness, colour or colour temperature also turns them on.
    pub on: Option<bool>,
    /// Brightness in percent, from 0 (dimmest, not off) to 100.
    pub brightness: Option<f64>,
    /// White colour temperature in kelvin, e.g. 2700 (warm) to 6500 (cool). Clamped to
    /// what the lights support. Cannot be combined with `color`.
    pub color_temperature_kelvin: Option<u32>,
    /// Colour as `#RRGGBB`, e.g. `#FF8800`. Only the hue counts: use `brightness` for
    /// the intensity. Cannot be combined with `color_temperature_kelvin`.
    pub color: Option<String>,
    /// Transition time in milliseconds. The bridge default (about 400 ms) applies when omitted.
    pub transition_ms: Option<u32>,
}

/// A validated `set_group` request.
#[derive(Debug, Clone, PartialEq)]
pub struct GroupChange {
    group: String,
    settings: Settings,
}

impl SetGroupParams {
    /// Checks what can be checked without asking the bridge.
    pub fn validate(self) -> Result<GroupChange, String> {
        let group = self.group.trim().to_owned();
        if group.is_empty() {
            return Err(
                "`group` is empty: give a room or zone id or name from list_groups, or `all`."
                    .into(),
            );
        }
        let settings = Settings::validate(
            self.on,
            self.brightness,
            self.color_temperature_kelvin,
            self.color.as_deref(),
            self.transition_ms,
        )?;
        Ok(GroupChange { group, settings })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct SetGroupResult {
    /// Identifier of the group that was changed.
    pub id: String,
    /// Name of the group that was changed.
    pub name: String,
    /// Requested: whether the lights were turned on (`true`) or off (`false`). Null if
    /// not part of the request; see `state` for what the lights show.
    pub on: Option<bool>,
    /// Requested: brightness sent to the lights, in percent. Null if not part of the request.
    pub brightness: Option<f64>,
    /// Requested: colour temperature sent to the lights, in kelvin, after clamping to
    /// their range. Null if not part of the request.
    pub color_temperature_kelvin: Option<u32>,
    /// Requested: colour sent to the lights, as CIE xy coordinates. Null if not part of
    /// the request.
    pub color_xy: Option<ColorXy>,
    /// Names of the lights of the group.
    pub lights: Vec<String>,
    /// Lights of the group that cannot apply every requested setting (e.g. a plug
    /// given a colour). They apply what they can, such as turning on.
    pub lights_partly_changed: Vec<String>,
    /// Actual state of the group, read from the bridge after the change. Null if it
    /// could not be read; the change was accepted all the same.
    pub state: Option<ActualGroupState>,
    /// Whether `state` is stable, every light having the on/off state and brightness
    /// requested (as far as it can dim). When false, `state` may be outdated or
    /// halfway through a transition, or a light may not respond: call `list_lights`
    /// later for the final state.
    pub state_settled: bool,
}

/// What the lights of a group show. Colours are only given light by light, since
/// they can differ.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct ActualGroupState {
    /// Whether at least one light of the group is on.
    pub on: bool,
    /// Average brightness in percent, as in `list_groups`: lights that are off are
    /// ignored. Null when no dimmable light is on.
    pub brightness: Option<f64>,
    /// State of each light of the group, sorted by name.
    pub lights: Vec<LightState>,
}

pub async fn apply(client: &HueClient, change: &GroupChange) -> Result<SetGroupResult, ToolError> {
    let snapshot = snapshot(client).await?;
    let group = snapshot.resolve(&change.group)?;
    let name = &group.name;
    let members = snapshot.members(group);
    let settings = &change.settings;

    let grouped_light = match &group.grouped_light {
        Some(id) if !members.is_empty() => id,
        _ => return Err(ToolError::Invalid(format!("{name} has no lights."))),
    };
    if settings.brightness.is_some() && members.iter().all(|light| light.dimming.is_none()) {
        return Err(ToolError::Invalid(format!(
            "No light of {name} can be dimmed: they can only be turned on or off."
        )));
    }
    if settings.color.is_some() && members.iter().all(|light| light.color.is_none()) {
        return Err(ToolError::Invalid(format!(
            "No light of {name} can show colours. Use `color_temperature_kelvin` for a warmer or cooler white."
        )));
    }
    let mirek = match settings.kelvin {
        None => None,
        Some(kelvin) => {
            // The widest range any light supports: each light clamps to its own.
            let schemas = members
                .iter()
                .filter_map(|light| light.color_temperature.as_ref()?.mirek_schema);
            let (min, max) = schemas
                .fold(None, |range: Option<(u16, u16)>, schema| {
                    let (min, max) = range.unwrap_or((schema.mirek_minimum, schema.mirek_maximum));
                    Some((min.min(schema.mirek_minimum), max.max(schema.mirek_maximum)))
                })
                .ok_or_else(|| {
                    ToolError::Invalid(format!(
                        "No light of {name} has an adjustable colour temperature."
                    ))
                })?;
            Some(clamped_mirek(kelvin, min, max))
        }
    };

    let partly: Vec<String> = members
        .iter()
        .filter(|light| {
            (settings.brightness.is_some() && light.dimming.is_none())
                || (settings.color.is_some() && light.color.is_none())
                || (mirek.is_some()
                    && light
                        .color_temperature
                        .as_ref()
                        .and_then(|t| t.mirek_schema)
                        .is_none())
        })
        .map(|light| light.metadata.name.clone())
        .collect();

    client
        .update_grouped_light(grouped_light, &settings.update(mirek))
        .await?;

    let read = read_back(
        settings.transition_ms,
        || async {
            let (mut lights, mut grouped_lights) =
                tokio::try_join!(client.lights(), client.grouped_lights())?;
            // Only this group: other lights may keep changing meanwhile.
            lights.retain(|light| group.light_ids.contains(&light.id));
            grouped_lights.retain(|grouped| &grouped.id == grouped_light);
            Ok(Snapshot {
                groups: Vec::new(),
                lights,
                grouped_lights,
            })
        },
        |read| {
            let lights = read.members(group);
            lights.len() == members.len() && lights.iter().all(|light| follows(light, settings))
        },
    )
    .await;

    Ok(SetGroupResult {
        id: group.id.clone(),
        name: name.clone(),
        on: settings.switched_on(),
        brightness: settings.brightness,
        color_temperature_kelvin: mirek.map(mirek_to_kelvin),
        color_xy: settings.color.map(Into::into),
        lights: members
            .iter()
            .map(|light| light.metadata.name.clone())
            .collect(),
        lights_partly_changed: partly,
        state: read.state.map(|read| {
            let GroupState { on, brightness, .. } = read.state(group);
            ActualGroupState {
                on,
                brightness,
                lights: read.members(group).into_iter().map(Into::into).collect(),
            }
        }),
        state_settled: read.settled,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hue::{
        ClientOptions,
        testing::{EVENING_ZONE, HOME, LIVING_ROOM, VALID_KEY, fake_bridge},
    };
    use crate::{config::AppKey, hue::lights::Dimming};

    fn params(group: &str) -> SetGroupParams {
        SetGroupParams {
            group: group.to_owned(),
            on: None,
            brightness: None,
            color_temperature_kelvin: None,
            color: None,
            transition_ms: None,
        }
    }

    async fn snapshot_of_fake_bridge() -> Snapshot {
        let bridge = fake_bridge().await;
        let client = HueClient::new(
            bridge.uri(),
            Some(AppKey::new(VALID_KEY)),
            None,
            ClientOptions::default(),
        )
        .unwrap();
        snapshot(&client).await.unwrap()
    }

    #[tokio::test]
    async fn resolves_groups_by_id_name_or_alias() {
        let snapshot = snapshot_of_fake_bridge().await;
        assert_eq!(snapshot.resolve(LIVING_ROOM).unwrap().id, LIVING_ROOM);
        assert_eq!(snapshot.resolve("soiree").unwrap().id, EVENING_ZONE);
        assert_eq!(snapshot.resolve("ALL").unwrap().id, HOME);
        assert_eq!(snapshot.resolve("all lights").unwrap().id, HOME);
        let err = match snapshot.resolve("Kitchen") {
            Err(ToolError::Invalid(message)) => message,
            other => panic!("{other:?}"),
        };
        assert!(err.contains("All lights, Living room, Soirée"), "{err}");
    }

    #[tokio::test]
    async fn a_room_called_all_wins_over_the_alias() {
        let mut snapshot = snapshot_of_fake_bridge().await;
        snapshot.groups[1].name = "All".to_owned();
        assert_eq!(snapshot.resolve("all").unwrap().kind, GroupKind::Room);
    }

    #[tokio::test]
    async fn a_room_called_all_lights_wins_over_the_home() {
        let mut snapshot = snapshot_of_fake_bridge().await;
        snapshot.groups[1].name = "All lights".to_owned();
        assert_eq!(snapshot.resolve("all lights").unwrap().id, LIVING_ROOM);
        // The home stays reachable by id.
        assert_eq!(snapshot.resolve(HOME).unwrap().kind, GroupKind::Home);
    }

    #[tokio::test]
    async fn an_ambiguous_all_never_falls_back_to_the_home() {
        let mut snapshot = snapshot_of_fake_bridge().await;
        snapshot.groups[1].name = "All".to_owned();
        snapshot.groups[2].name = "all".to_owned();
        let err = match snapshot.resolve("ALL") {
            Err(ToolError::Invalid(message)) => message,
            other => panic!("expected an ambiguity error, got {other:?}"),
        };
        assert!(
            err.contains(LIVING_ROOM) && err.contains(EVENING_ZONE) && !err.contains(HOME),
            "{err}"
        );
    }

    #[tokio::test]
    async fn brightness_is_null_while_no_dimmable_light_is_on() {
        let mut snapshot = snapshot_of_fake_bridge().await;
        // Only the plug stays on; the bridge then reports 0 for the groups.
        for light in &mut snapshot.lights {
            light.on.on = light.dimming.is_none();
        }
        for grouped in &mut snapshot.grouped_lights {
            grouped.dimming = Some(Dimming { brightness: 0.0 });
        }
        let home = snapshot.state(&snapshot.groups[0]);
        assert!(home.on);
        assert_eq!(home.brightness, None);

        snapshot.lights[0].on.on = true; // the desk lamp, dimmable
        assert_eq!(snapshot.state(&snapshot.groups[0]).brightness, Some(0.0));
    }

    #[test]
    fn validation_requires_a_group_and_a_change() {
        assert!(
            params(" ")
                .validate()
                .unwrap_err()
                .contains("`group` is empty")
        );
        assert!(
            params("all")
                .validate()
                .unwrap_err()
                .contains("Nothing to change")
        );
    }
}
