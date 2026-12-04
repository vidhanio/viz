//! Versioned, tolerant client-local preferences schema persisted to
//! `$XDG_STATE_HOME/viz/desktop.json`.
//!
//! Server-shared state (pins, order, settle, snooze, project settings, unread)
//! lives in the viz server database. This schema holds only client-local UI
//! preferences: panel widths, sidebar open state, collapsed shelves, favorite
//! models, and window geometry.

use std::collections::BTreeSet;

use serde::{Deserialize, Deserializer, Serialize};

use super::sidebar::SHELF_SETTLED;

/// Current schema version written to `desktop.json`.
pub const PREFS_VERSION: u32 = 1;

/// Default collapsed shelves on a fresh workspace (Working starts open;
/// Settled starts collapsed).
#[must_use]
pub fn default_collapsed_shelves() -> BTreeSet<String> {
    BTreeSet::from([SHELF_SETTLED.to_owned()])
}

/// Persisted window dimensions in points.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowGeometry {
    /// Window width in points.
    pub width: f32,
    /// Window height in points.
    pub height: f32,
}

/// Client-local desktop preferences.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Prefs {
    /// Schema version (currently [`PREFS_VERSION`]).
    #[serde(deserialize_with = "lenient")]
    pub version: u32,
    /// Saved sidebar width in points.
    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub sidebar_width: Option<f32>,
    /// Whether the sidebar is open.
    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub sidebar_open: Option<bool>,
    /// Saved right-hand inspector width in points.
    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub inspector_width: Option<f32>,
    /// Whether the right-hand inspector is open.
    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub inspector_open: Option<bool>,
    /// Shelf names collapsed in the sidebar triage view.
    #[serde(deserialize_with = "lenient_shelves")]
    pub collapsed_shelves: BTreeSet<String>,
    /// User-starred model identifiers (`harness/model` or model id).
    #[serde(deserialize_with = "lenient", skip_serializing_if = "Vec::is_empty")]
    pub favorite_models: Vec<String>,
    /// Last recorded window size.
    #[serde(deserialize_with = "lenient", skip_serializing_if = "Option::is_none")]
    pub window: Option<WindowGeometry>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            version: PREFS_VERSION,
            sidebar_width: None,
            sidebar_open: None,
            inspector_width: None,
            inspector_open: None,
            collapsed_shelves: default_collapsed_shelves(),
            favorite_models: Vec::new(),
            window: None,
        }
    }
}

impl Prefs {
    /// Parses `desktop.json` tolerantly: invalid JSON returns defaults, unknown
    /// keys are ignored, and any individually malformed field falls back to its
    /// default without discarding sibling preferences.
    #[must_use]
    pub fn from_bytes(bytes: &[u8]) -> Self {
        serde_json::from_slice::<Self>(bytes)
            .map(Self::normalized)
            .unwrap_or_default()
    }

    /// Serializes preferences deterministically with the current schema
    /// version.
    ///
    /// # Panics
    ///
    /// Never in practice: every field is plain data that `serde_json` can
    /// always encode.
    #[must_use]
    pub fn to_json(&self) -> String {
        let prefs = Self {
            version: PREFS_VERSION,
            ..self.clone().normalized()
        };
        serde_json::to_string(&prefs).expect("preferences serialize")
    }

    /// Drops dimensions that are not positive and finite, and repeated
    /// favorites.
    fn normalized(mut self) -> Self {
        let positive = |value: &f32| value.is_finite() && *value > 0.0;
        self.sidebar_width = self.sidebar_width.filter(positive);
        self.inspector_width = self.inspector_width.filter(positive);
        self.window = self
            .window
            .filter(|window| positive(&window.width) && positive(&window.height));
        let mut seen = BTreeSet::new();
        self.favorite_models
            .retain(|model| seen.insert(model.clone()));
        self
    }
}

/// A field that falls back to its default when malformed, rather than failing
/// the whole file. The value is buffered first so the parser stays in step.
fn lenient<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(T::deserialize(value).unwrap_or_default())
}

/// [`lenient`], falling back to [`default_collapsed_shelves`].
fn lenient_shelves<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<BTreeSet<String>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(BTreeSet::deserialize(value).unwrap_or_else(|_| default_collapsed_shelves()))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A malformed field falls back on its own; its siblings survive, and
    /// the file round-trips.
    #[test]
    fn a_malformed_field_keeps_its_siblings() {
        let prefs = Prefs::from_bytes(
            br#"{"sidebarWidth":"wide","sidebarOpen":true,"collapsedShelves":7,
                "favoriteModels":["a","b","a"],"window":{"width":800,"height":-1},
                "unknown":{"nested":[1]}}"#,
        );
        assert_eq!(
            prefs,
            Prefs {
                sidebar_open: Some(true),
                favorite_models: vec!["a".into(), "b".into()],
                ..Prefs::default()
            }
        );
        assert_eq!(Prefs::from_bytes(prefs.to_json().as_bytes()), prefs);
    }
}
