//! The `list_lights` and `set_light` tools.

use rmcp::schemars::{self, JsonSchema};
use serde::{Deserialize, Serialize};
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use super::ToolError;
use crate::hue::{
    HueClient,
    color_names::{name_of_hex, name_of_kelvin},
    lights::{
        ColorUpdate, Dimming, Dynamics, Light, LightUpdate, MirekUpdate, OnState, Xy, hex_to_xy,
        kelvin_to_mirek, mirek_to_kelvin, xy_to_hex,
    },
};

/// Colour temperatures accepted before clamping to what the light supports.
const KELVIN_RANGE: std::ops::RangeInclusive<u32> = 1000..=20_000;

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct LightList {
    /// Every light known to the bridge, sorted by name.
    pub lights: Vec<LightState>,
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct LightState {
    /// Identifier of the light, accepted by `set_light`.
    pub id: String,
    /// Name given to the light in the Hue app.
    pub name: String,
    /// Whether the light is on.
    pub on: bool,
    /// Brightness in percent (0 is the dimmest level, not off). Null if the light cannot dim.
    pub brightness: Option<f64>,
    /// Current colour temperature in kelvin. Null while the light shows a colour, or if it has no white tunable.
    pub color_temperature_kelvin: Option<u32>,
    /// Colour temperatures the light supports. Null if it has none.
    pub color_temperature_range_kelvin: Option<KelvinRange>,
    /// Whether the light can show colours (set with `color` in `set_light`).
    pub supports_color: bool,
    /// Current colour as CIE xy coordinates. Null if the light cannot show colours.
    pub color_xy: Option<ColorXy>,
    /// Current colour as `#RRGGBB`, at full intensity (see `brightness` for how bright
    /// it is). Same form as `color` in `set_light`. Null if the light cannot show colours.
    pub color_hex: Option<String>,
    /// Approximate name of what the light shows, e.g. `orange`, `lime green` or
    /// `warm white`. Null if the light has neither colours nor a tunable white.
    pub color_name: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, JsonSchema)]
pub struct KelvinRange {
    /// Warmest supported temperature.
    pub min: u32,
    /// Coolest supported temperature.
    pub max: u32,
}

/// CIE 1931 chromaticity coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, JsonSchema)]
pub struct ColorXy {
    pub x: f64,
    pub y: f64,
}

impl From<Xy> for ColorXy {
    fn from(xy: Xy) -> Self {
        Self { x: xy.x, y: xy.y }
    }
}

impl From<&Light> for LightState {
    fn from(light: &Light) -> Self {
        let temperature = light.color_temperature.as_ref();
        let kelvin = temperature
            .filter(|t| t.mirek_valid)
            .and_then(|t| t.mirek)
            .map(mirek_to_kelvin);
        let color_hex = light.color.and_then(|color| xy_to_hex(color.xy));
        // In white mode the temperature names the light better than its xy.
        let color_name = kelvin
            .map(name_of_kelvin)
            .or_else(|| color_hex.as_deref().and_then(name_of_hex))
            .map(str::to_owned);
        Self {
            id: light.id.clone(),
            name: light.metadata.name.clone(),
            on: light.on.on,
            brightness: light
                .dimming
                .map(|dimming| (dimming.brightness * 10.0).round() / 10.0),
            color_temperature_kelvin: kelvin,
            color_temperature_range_kelvin: temperature.and_then(|t| t.mirek_schema).map(
                |schema| KelvinRange {
                    min: mirek_to_kelvin(schema.mirek_maximum),
                    max: mirek_to_kelvin(schema.mirek_minimum),
                },
            ),
            supports_color: light.color.is_some(),
            color_xy: light.color.map(|color| color.xy.into()),
            color_hex,
            color_name,
        }
    }
}

pub async fn list(client: &HueClient) -> Result<LightList, ToolError> {
    let mut lights: Vec<LightState> = client.lights().await?.iter().map(Into::into).collect();
    lights.sort_by_key(|light| light.name.to_lowercase());
    Ok(LightList { lights })
}

#[derive(Debug, Clone, PartialEq, Deserialize, JsonSchema)]
pub struct SetLightParams {
    /// The light to change: its `id` from `list_lights`, or its name (case does not matter).
    pub light: String,
    /// `true` to turn the light on, `false` to turn it off. When omitted, setting a
    /// brightness, colour or colour temperature also turns the light on.
    pub on: Option<bool>,
    /// Brightness in percent, from 0 (dimmest, not off) to 100.
    pub brightness: Option<f64>,
    /// White colour temperature in kelvin, e.g. 2700 (warm) to 6500 (cool). Clamped to
    /// what the light supports. Cannot be combined with `color`.
    pub color_temperature_kelvin: Option<u32>,
    /// Colour as `#RRGGBB`, e.g. `#FF8800`. Only the hue counts: use `brightness` for
    /// the intensity. Cannot be combined with `color_temperature_kelvin`.
    pub color: Option<String>,
    /// Transition time in milliseconds. The bridge default (about 400 ms) applies when omitted.
    pub transition_ms: Option<u32>,
}

/// A validated `set_light` request.
#[derive(Debug, Clone, PartialEq)]
pub struct LightChange {
    light: String,
    on: Option<bool>,
    brightness: Option<f64>,
    kelvin: Option<u32>,
    color: Option<Xy>,
    transition_ms: Option<u32>,
}

impl SetLightParams {
    /// Checks what can be checked without asking the bridge.
    pub fn validate(self) -> Result<LightChange, String> {
        let light = self.light.trim().to_owned();
        if light.is_empty() {
            return Err("`light` is empty: give a light id or name from list_lights.".into());
        }
        if self.on.is_none()
            && self.brightness.is_none()
            && self.color_temperature_kelvin.is_none()
            && self.color.is_none()
        {
            return Err(
                "Nothing to change: set at least one of `on`, `brightness`, `color_temperature_kelvin` or `color`."
                    .into(),
            );
        }
        if let Some(brightness) = self.brightness
            && !(0.0..=100.0).contains(&brightness)
        {
            return Err(format!(
                "`brightness` must be between 0 and 100 (got {brightness})."
            ));
        }
        if let Some(kelvin) = self.color_temperature_kelvin
            && !KELVIN_RANGE.contains(&kelvin)
        {
            return Err(format!(
                "`color_temperature_kelvin` must be between {} and {} (got {kelvin}); most lights support 2000 to 6500.",
                KELVIN_RANGE.start(),
                KELVIN_RANGE.end()
            ));
        }
        if self.color.is_some() && self.color_temperature_kelvin.is_some() {
            return Err(
                "Set either `color` or `color_temperature_kelvin`, not both: a light shows one or the other."
                    .into(),
            );
        }
        let color = self
            .color
            .as_deref()
            .map(hex_to_xy)
            .transpose()
            .map_err(|err| format!("`color`: {err}."))?;
        Ok(LightChange {
            light,
            on: self.on,
            brightness: self.brightness,
            kelvin: self.color_temperature_kelvin,
            color,
            transition_ms: self.transition_ms,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
pub struct SetLightResult {
    /// Identifier of the light that was changed.
    pub id: String,
    /// Name of the light that was changed.
    pub name: String,
    /// Whether the light was turned on (`true`) or off (`false`); null if left as it was.
    pub on: Option<bool>,
    /// Brightness sent to the light, in percent.
    pub brightness: Option<f64>,
    /// Colour temperature sent to the light, in kelvin, after clamping to its range.
    pub color_temperature_kelvin: Option<u32>,
    /// Colour sent to the light, as CIE xy coordinates.
    pub color_xy: Option<ColorXy>,
}

pub async fn apply(client: &HueClient, change: &LightChange) -> Result<SetLightResult, ToolError> {
    let lights = client.lights().await?;
    let light = resolve(&lights, &change.light)?;
    let name = &light.metadata.name;

    if change.brightness.is_some() && light.dimming.is_none() {
        return Err(ToolError::Invalid(format!(
            "{name} cannot be dimmed: it can only be turned on or off."
        )));
    }
    if change.color.is_some() && light.color.is_none() {
        let hint = if light.color_temperature.is_some() {
            " Use `color_temperature_kelvin` for a warmer or cooler white."
        } else {
            ""
        };
        return Err(ToolError::Invalid(format!(
            "{name} cannot show colours.{hint}"
        )));
    }
    let mirek = match change.kelvin {
        None => None,
        Some(kelvin) => {
            let schema = light
                .color_temperature
                .as_ref()
                .and_then(|t| t.mirek_schema)
                .ok_or_else(|| {
                    ToolError::Invalid(format!("{name} has no adjustable colour temperature."))
                })?;
            let mirek = kelvin_to_mirek(kelvin).clamp(
                u32::from(schema.mirek_minimum),
                u32::from(schema.mirek_maximum),
            );
            Some(u16::try_from(mirek).expect("clamped to a u16 range"))
        }
    };

    // Adjusting a light that is off means wanting to see it, unless told otherwise.
    let adjusts = change.brightness.is_some() || mirek.is_some() || change.color.is_some();
    let on = change.on.or(adjusts.then_some(true));
    let update = LightUpdate {
        on: on.map(|on| OnState { on }),
        dimming: change.brightness.map(|brightness| Dimming { brightness }),
        color_temperature: mirek.map(|mirek| MirekUpdate { mirek }),
        color: change.color.map(|xy| ColorUpdate { xy }),
        dynamics: change.transition_ms.map(|duration| Dynamics { duration }),
    };
    client.update_light(&light.id, &update).await?;

    Ok(SetLightResult {
        id: light.id.clone(),
        name: name.clone(),
        on,
        brightness: change.brightness,
        color_temperature_kelvin: mirek.map(mirek_to_kelvin),
        color_xy: change.color.map(Into::into),
    })
}

/// A light name folded for lookup: case and accents ignored, so that "sejour"
/// finds "Séjour".
fn name_key(name: &str) -> String {
    name.trim()
        .nfd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase()
}

/// Finds a light by id, or else by name.
fn resolve<'a>(lights: &'a [Light], wanted: &str) -> Result<&'a Light, ToolError> {
    if let Some(light) = lights.iter().find(|light| light.id == wanted) {
        return Ok(light);
    }
    let wanted_key = name_key(wanted);
    let named: Vec<_> = lights
        .iter()
        .filter(|light| name_key(&light.metadata.name) == wanted_key)
        .collect();
    match named.as_slice() {
        [light] => Ok(light),
        [] => {
            let mut names: Vec<_> = lights.iter().map(|l| l.metadata.name.as_str()).collect();
            names.sort_by_key(|name| name.to_lowercase());
            Err(ToolError::Invalid(if names.is_empty() {
                "The bridge has no lights.".to_owned()
            } else {
                format!(
                    "No light is named {wanted:?}. Known lights: {}.",
                    names.join(", ")
                )
            }))
        }
        several => {
            let ids: Vec<_> = several.iter().map(|l| l.id.as_str()).collect();
            Err(ToolError::Invalid(format!(
                "Several lights are named {wanted:?} ({}): pass the id of the one to change.",
                ids.join(", ")
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hue::testing::{DESK_LAMP, HALLWAY, LIGHTS_BODY, PLUG};

    fn lights() -> Vec<Light> {
        #[derive(Deserialize)]
        struct Body {
            data: Vec<Light>,
        }
        serde_json::from_str::<Body>(LIGHTS_BODY).unwrap().data
    }

    fn params(light: &str) -> SetLightParams {
        SetLightParams {
            light: light.to_owned(),
            on: None,
            brightness: None,
            color_temperature_kelvin: None,
            color: None,
            transition_ms: None,
        }
    }

    fn invalid(err: ToolError) -> String {
        match err {
            ToolError::Invalid(message) => message,
            other => panic!("expected an invalid request, got {other:?}"),
        }
    }

    #[test]
    fn describes_each_kind_of_light() {
        let states: Vec<LightState> = lights().iter().map(Into::into).collect();
        assert_eq!(
            states[0],
            LightState {
                id: DESK_LAMP.to_owned(),
                name: "Desk lamp".to_owned(),
                on: true,
                brightness: Some(79.8),
                color_temperature_kelvin: None,
                color_temperature_range_kelvin: Some(KelvinRange {
                    min: 2000,
                    max: 6536
                }),
                supports_color: true,
                color_xy: Some(ColorXy {
                    x: 0.4605,
                    y: 0.2255
                }),
                color_hex: Some("#FF58BF".to_owned()),
                color_name: Some("light pink".to_owned()),
            }
        );
        assert_eq!(states[1].color_temperature_kelvin, Some(2732));
        assert!(!states[1].supports_color && states[1].color_xy.is_none());
        assert!(states[1].color_hex.is_none());
        assert_eq!(states[1].color_name.as_deref(), Some("warm white"));
        assert!(states[2].color_name.is_none());
        assert_eq!(
            (
                states[2].brightness,
                states[2].color_temperature_range_kelvin
            ),
            (None, None)
        );
    }

    #[test]
    fn resolves_by_id_or_by_name_ignoring_case() {
        let lights = lights();
        assert_eq!(resolve(&lights, HALLWAY).unwrap().id, HALLWAY);
        assert_eq!(resolve(&lights, "DESK LAMP").unwrap().id, DESK_LAMP);
    }

    #[test]
    fn unknown_name_lists_known_lights() {
        let message = invalid(resolve(&lights(), "Kitchen").unwrap_err());
        assert!(message.contains("Desk lamp, Hallway, Plug"), "{message}");
    }

    #[test]
    fn ambiguous_name_asks_for_an_id() {
        let mut lights = lights();
        lights[2].metadata.name = "Hallway".to_owned();
        let message = invalid(resolve(&lights, "hallway").unwrap_err());
        assert!(
            message.contains(HALLWAY) && message.contains(PLUG),
            "{message}"
        );
    }

    #[test]
    fn matches_names_with_accents() {
        let mut lights = lights();
        lights[0].metadata.name = "Séjour".to_owned();
        for wanted in ["SÉJOUR", "sejour", "Sejour"] {
            assert_eq!(resolve(&lights, wanted).unwrap().id, DESK_LAMP, "{wanted}");
        }
    }

    #[test]
    fn names_differing_only_by_accents_are_ambiguous() {
        let mut lights = lights();
        lights[0].metadata.name = "Séjour".to_owned();
        lights[1].metadata.name = "Sejour".to_owned();
        let message = invalid(resolve(&lights, "sejour").unwrap_err());
        assert!(
            message.contains(DESK_LAMP) && message.contains(HALLWAY),
            "{message}"
        );
    }

    #[test]
    fn validation_rejects_bad_requests() {
        let cases = [
            (params(" "), "empty"),
            (params("Hallway"), "Nothing to change"),
            (
                SetLightParams {
                    brightness: Some(120.0),
                    ..params("Hallway")
                },
                "between 0 and 100",
            ),
            (
                SetLightParams {
                    color_temperature_kelvin: Some(500),
                    ..params("Hallway")
                },
                "between 1000 and 20000",
            ),
            (
                SetLightParams {
                    color: Some("#FF0000".to_owned()),
                    color_temperature_kelvin: Some(2700),
                    ..params("Desk lamp")
                },
                "not both",
            ),
            (
                SetLightParams {
                    color: Some("orange".to_owned()),
                    ..params("Desk lamp")
                },
                "#RRGGBB",
            ),
        ];
        for (params, expected) in cases {
            let err = params.clone().validate().unwrap_err();
            assert!(err.contains(expected), "{params:?}: {err}");
        }
    }

    #[test]
    fn validation_converts_the_colour() {
        let change = SetLightParams {
            color: Some("#ff0000".to_owned()),
            ..params(" Desk lamp ")
        }
        .validate()
        .unwrap();
        assert_eq!(change.light, "Desk lamp");
        assert_eq!(
            change.color,
            Some(Xy {
                x: 0.7006,
                y: 0.2993
            })
        );
    }
}
