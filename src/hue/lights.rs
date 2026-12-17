//! Lights of the CLIP v2 API, and conversions between Hue and common colour units.

use serde::{Deserialize, Serialize};

use super::{HueClient, HueError};

const LIGHT: &str = "light";

/// A light as the bridge describes it. Features a light lacks are absent.
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Light {
    pub id: String,
    pub metadata: Metadata,
    pub on: OnState,
    pub dimming: Option<Dimming>,
    pub color_temperature: Option<ColorTemperature>,
    pub color: Option<Color>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Metadata {
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OnState {
    pub on: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Dimming {
    /// Percent, 0 being the dimmest level rather than off.
    pub brightness: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct ColorTemperature {
    /// Null while the light shows a colour rather than a white.
    pub mirek: Option<u16>,
    #[serde(default)]
    pub mirek_valid: bool,
    pub mirek_schema: Option<MirekSchema>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct MirekSchema {
    pub mirek_minimum: u16,
    pub mirek_maximum: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub struct Color {
    pub xy: Xy,
}

/// A colour as CIE 1931 xy chromaticity coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Xy {
    pub x: f64,
    pub y: f64,
}

/// A change to a light. Unset fields are left unchanged.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct LightUpdate {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub on: Option<OnState>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dimming: Option<Dimming>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color_temperature: Option<MirekUpdate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<ColorUpdate>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dynamics: Option<Dynamics>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct MirekUpdate {
    pub mirek: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct ColorUpdate {
    pub xy: Xy,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct Dynamics {
    /// Transition time in milliseconds.
    pub duration: u32,
}

impl HueClient {
    pub async fn lights(&self) -> Result<Vec<Light>, HueError> {
        self.get_resources(LIGHT).await
    }

    pub async fn update_light(&self, id: &str, update: &LightUpdate) -> Result<(), HueError> {
        self.put_resource(LIGHT, id, update).await
    }
}

/// Mirek (micro reciprocal degree) is how Hue expresses colour temperature.
pub fn kelvin_to_mirek(kelvin: u32) -> u32 {
    (1_000_000.0 / f64::from(kelvin.max(1))).round() as u32
}

pub fn mirek_to_kelvin(mirek: u16) -> u32 {
    (1_000_000.0 / f64::from(mirek.max(1))).round() as u32
}

/// Converts a `#RRGGBB` colour to xy, as Philips documents it: sRGB gamma
/// removed, then the wide-gamut D65 matrix. Brightness is set separately.
pub fn hex_to_xy(hex: &str) -> Result<Xy, String> {
    let digits = hex.trim().trim_start_matches('#');
    let invalid = || format!("{hex:?} is not a colour: use the #RRGGBB form, e.g. #FF8800");
    if digits.len() != 6 || !digits.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let channel = |index: usize| {
        let value = u8::from_str_radix(&digits[index..index + 2], 16).map_err(|_| invalid())?;
        let value = f64::from(value) / 255.0;
        Ok::<_, String>(if value > 0.04045 {
            ((value + 0.055) / 1.055).powf(2.4)
        } else {
            value / 12.92
        })
    };
    let (r, g, b) = (channel(0)?, channel(2)?, channel(4)?);
    let x = r * 0.664_511 + g * 0.154_324 + b * 0.162_028;
    let y = r * 0.283_881 + g * 0.668_433 + b * 0.047_685;
    let z = r * 0.000_088 + g * 0.072_310 + b * 0.986_039;
    let sum = x + y + z;
    if sum == 0.0 {
        return Err("black has no hue: turn the light off or lower its brightness instead".into());
    }
    let round = |v: f64| (v * 10_000.0).round() / 10_000.0;
    Ok(Xy {
        x: round(x / sum),
        y: round(y / sum),
    })
}

/// Converts xy back to the brightest `#RRGGBB` of that hue: the inverse of
/// [`hex_to_xy`]. Colours outside sRGB are clipped to its nearest edge.
/// Returns `None` for coordinates that are not a colour (y not positive).
pub fn xy_to_hex(xy: Xy) -> Option<String> {
    if xy.y <= 0.0 || !xy.y.is_finite() || !xy.x.is_finite() {
        return None;
    }
    // Brightness is reported separately, so take Y = 1 and scale up afterwards.
    let big_x = xy.x / xy.y;
    let big_z = (1.0 - xy.x - xy.y) / xy.y;
    let linear = [
        big_x * 1.656_492 - 0.354_851 - big_z * 0.255_038,
        -big_x * 0.707_196 + 1.655_397 + big_z * 0.036_152,
        big_x * 0.051_713 - 0.121_364 + big_z * 1.011_530,
    ]
    .map(|v| v.max(0.0));
    let max = linear.iter().copied().fold(0.0, f64::max);
    if max <= 0.0 {
        return None;
    }
    let [r, g, b] = linear.map(|v| {
        let v = v / max;
        let encoded = if v > 0.003_130_8 {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        } else {
            v * 12.92
        };
        (encoded.clamp(0.0, 1.0) * 255.0).round() as u8
    });
    Some(format!("#{r:02X}{g:02X}{b:02X}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_xy_back_to_hex() {
        for hex in [
            "#FF0000", "#00FF00", "#0000FF", "#FF8800", "#00FFFF", "#FF00FF",
        ] {
            assert_eq!(
                xy_to_hex(hex_to_xy(hex).unwrap()).as_deref(),
                Some(hex),
                "{hex}"
            );
        }
        // A colour outside sRGB is clipped, but keeps its hue.
        let green = xy_to_hex(Xy { x: 0.3, y: 0.6 }).unwrap();
        assert!(green.starts_with('#') && &green[3..5] == "FF", "{green}");
        assert_eq!(xy_to_hex(Xy { x: 0.3, y: 0.0 }), None);
    }

    #[test]
    fn converts_between_kelvin_and_mirek() {
        assert_eq!(kelvin_to_mirek(2700), 370);
        assert_eq!(kelvin_to_mirek(6500), 154);
        assert_eq!(mirek_to_kelvin(370), 2703);
        assert_eq!(mirek_to_kelvin(153), 6536);
    }

    #[test]
    fn converts_primary_colours_to_xy() {
        assert_eq!(
            hex_to_xy("#FF0000").unwrap(),
            Xy {
                x: 0.7006,
                y: 0.2993
            }
        );
        assert_eq!(
            hex_to_xy("00ff00").unwrap(),
            Xy {
                x: 0.1724,
                y: 0.7468
            }
        );
        assert_eq!(
            hex_to_xy(" #0000FF ").unwrap(),
            Xy {
                x: 0.1355,
                y: 0.0399
            }
        );
    }

    #[test]
    fn white_is_near_the_d65_white_point() {
        let xy = hex_to_xy("#FFFFFF").unwrap();
        assert!(
            (xy.x - 0.3227).abs() < 0.001 && (xy.y - 0.329).abs() < 0.001,
            "{xy:?}"
        );
    }

    #[test]
    fn rejects_malformed_and_black_colours() {
        for bad in ["red", "#FFF", "#GG0000", "#FF00001", ""] {
            let err = hex_to_xy(bad).unwrap_err();
            assert!(err.contains("#RRGGBB"), "{bad}: {err}");
        }
        assert!(hex_to_xy("#000000").unwrap_err().contains("black"));
    }

    #[test]
    fn update_only_serializes_the_changes() {
        let update = LightUpdate {
            on: Some(OnState { on: true }),
            dimming: Some(Dimming { brightness: 40.0 }),
            ..LightUpdate::default()
        };
        assert_eq!(
            serde_json::to_string(&update).unwrap(),
            r#"{"on":{"on":true},"dimming":{"brightness":40.0}}"#
        );
    }

    #[test]
    fn reads_a_light_without_optional_features() {
        let plug: Light = serde_json::from_str(
            r#"{"id":"3f1c","type":"light","metadata":{"name":"Plug","archetype":"plug"},"on":{"on":false},"mode":"normal"}"#,
        )
        .unwrap();
        assert_eq!(plug.metadata.name, "Plug");
        assert!(plug.dimming.is_none() && plug.color.is_none() && plug.color_temperature.is_none());
    }
}
