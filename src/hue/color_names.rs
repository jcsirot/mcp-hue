//! Approximate English names for light colours, for clients that cannot read
//! xy coordinates or hex codes reliably.

/// Named colours, all at full intensity since brightness is reported apart.
/// Saturated hues every 30°, paler tints of the most common ones, and white.
const NAMED_COLORS: &[(&str, &str)] = &[
    ("#FF0000", "red"),
    ("#FF8000", "orange"),
    ("#FFFF00", "yellow"),
    ("#80FF00", "lime green"),
    ("#00FF00", "green"),
    ("#00FF80", "spring green"),
    ("#00FFFF", "cyan"),
    ("#0080FF", "azure"),
    ("#0000FF", "blue"),
    ("#8000FF", "violet"),
    ("#FF00FF", "magenta"),
    ("#FF0080", "deep pink"),
    ("#FF8080", "salmon"),
    ("#FFC080", "warm white"),
    ("#FFFF80", "light yellow"),
    ("#80FF80", "light green"),
    ("#80FFFF", "light cyan"),
    ("#80BFFF", "light blue"),
    ("#BF80FF", "lavender"),
    ("#FF80BF", "light pink"),
    ("#FFFFFF", "white"),
];

/// Name of the listed colour closest to `#RRGGBB`, or `None` if it is not a
/// colour. Compared by hue and saturation only, on the HSV colour wheel.
pub fn name_of_hex(hex: &str) -> Option<&'static str> {
    let target = wheel_position(hex)?;
    NAMED_COLORS
        .iter()
        .map(|(named, name)| {
            let (x, y) = wheel_position(named).expect("valid table entry");
            ((x - target.0).powi(2) + (y - target.1).powi(2), *name)
        })
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, name)| name)
}

/// Name of a white of the given colour temperature.
pub fn name_of_kelvin(kelvin: u32) -> &'static str {
    match kelvin {
        ..2500 => "candlelight",
        2500..3500 => "warm white",
        3500..5000 => "neutral white",
        _ => "cool white",
    }
}

/// A point on the HSV wheel: angle is hue, distance from the centre is
/// saturation, so white sits at the centre.
fn wheel_position(hex: &str) -> Option<(f64, f64)> {
    let digits = hex.trim().trim_start_matches('#');
    if digits.len() != 6 {
        return None;
    }
    let channel = |i: usize| {
        u8::from_str_radix(digits.get(i..i + 2)?, 16)
            .ok()
            .map(|v| f64::from(v) / 255.0)
    };
    let (r, g, b) = (channel(0)?, channel(2)?, channel(4)?);
    let max = r.max(g).max(b);
    let min = r.min(g).min(b);
    if max == 0.0 {
        return None;
    }
    let chroma = max - min;
    let saturation = chroma / max;
    let hue_sector = if chroma == 0.0 {
        0.0
    } else if max == r {
        ((g - b) / chroma).rem_euclid(6.0)
    } else if max == g {
        (b - r) / chroma + 2.0
    } else {
        (r - g) / chroma + 4.0
    };
    let angle = hue_sector * std::f64::consts::FRAC_PI_3;
    Some((saturation * angle.cos(), saturation * angle.sin()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hue::lights::{Xy, xy_to_hex};

    #[test]
    fn every_listed_colour_is_named_after_itself() {
        for (hex, name) in NAMED_COLORS {
            assert_eq!(name_of_hex(hex), Some(*name), "{hex}");
        }
    }

    #[test]
    fn names_nearby_colours() {
        assert_eq!(name_of_hex("#FF7010"), Some("orange"));
        assert_eq!(name_of_hex("#1020F0"), Some("blue"));
        assert_eq!(name_of_hex("#FFF8F0"), Some("white"));
        assert_eq!(name_of_hex("#E00000"), Some("red"));
        assert_eq!(name_of_hex("#000000"), None);
        assert_eq!(name_of_hex("nope"), None);
    }

    #[test]
    fn names_colours_reported_by_the_bridge() {
        let name = |x, y| name_of_hex(&xy_to_hex(Xy { x, y }).unwrap());
        assert_eq!(name(0.3, 0.6), Some("lime green"));
        assert_eq!(name(0.7006, 0.2993), Some("red"));
        assert_eq!(name(0.1355, 0.0399), Some("blue"));
    }

    #[test]
    fn names_whites_by_temperature() {
        assert_eq!(name_of_kelvin(2000), "candlelight");
        assert_eq!(name_of_kelvin(2700), "warm white");
        assert_eq!(name_of_kelvin(4000), "neutral white");
        assert_eq!(name_of_kelvin(6500), "cool white");
    }
}
