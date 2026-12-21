//! Lookup of a light, room or zone by id or by name.

use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use super::ToolError;

/// What is being looked up, for error messages.
pub struct Kind {
    /// e.g. `light`.
    pub singular: &'static str,
    /// e.g. `lights`.
    pub plural: &'static str,
    /// The tool listing them, e.g. `list_lights`.
    pub list_tool: &'static str,
}

/// A name folded for lookup: case and accents ignored, so that "sejour" finds
/// "Séjour".
pub fn name_key(name: &str) -> String {
    name.trim()
        .nfd()
        .filter(|c| !is_combining_mark(*c))
        .collect::<String>()
        .to_lowercase()
}

/// Finds an item by id, or else by name.
pub fn resolve<'a, T>(
    items: &'a [T],
    wanted: &str,
    id: impl Fn(&T) -> &str,
    name: impl Fn(&T) -> &str,
    kind: &Kind,
) -> Result<&'a T, ToolError> {
    if let Some(item) = items.iter().find(|item| id(item) == wanted) {
        return Ok(item);
    }
    let wanted_key = name_key(wanted);
    let named: Vec<_> = items
        .iter()
        .filter(|item| name_key(name(item)) == wanted_key)
        .collect();
    match named.as_slice() {
        [item] => Ok(item),
        [] => {
            let mut names: Vec<_> = items.iter().map(&name).collect();
            names.sort_by_key(|name| name.to_lowercase());
            Err(ToolError::Invalid(if names.is_empty() {
                format!("The bridge has no {}.", kind.plural)
            } else {
                format!(
                    "No {} is named {wanted:?}. Known {}: {}.",
                    kind.singular,
                    kind.plural,
                    names.join(", ")
                )
            }))
        }
        several => {
            let ids: Vec<_> = several.iter().map(|item| id(item)).collect();
            Err(ToolError::Invalid(format!(
                "Several {} are named {wanted:?} ({}): pass the id of the one to change, from {}.",
                kind.plural,
                ids.join(", "),
                kind.list_tool
            )))
        }
    }
}
