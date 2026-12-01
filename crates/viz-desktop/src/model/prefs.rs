//! Versioned, tolerant client-local preferences schema persisted to
//! `$XDG_STATE_HOME/viz/desktop.json`.
//!
//! Server-shared state (pins, order, settle, snooze, project settings, unread)
//! lives in the viz server database. This schema holds only client-local UI
//! preferences: panel widths, sidebar open state, collapsed shelves, favorite
//! models, and window geometry.

use std::collections::BTreeSet;

use serde_json::{Map, Value, json};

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
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowGeometry {
    /// Window width in points.
    pub width: f32,
    /// Window height in points.
    pub height: f32,
}

/// Client-local desktop preferences.
#[derive(Debug, Clone, PartialEq)]
pub struct Prefs {
    /// Schema version (currently [`PREFS_VERSION`]).
    pub version: u32,
    /// Saved sidebar width in points.
    pub sidebar_width: Option<f32>,
    /// Whether the sidebar is open.
    pub sidebar_open: Option<bool>,
    /// Saved right-hand inspector width in points.
    pub inspector_width: Option<f32>,
    /// Whether the right-hand inspector is open.
    pub inspector_open: Option<bool>,
    /// Shelf names collapsed in the sidebar triage view.
    pub collapsed_shelves: BTreeSet<String>,
    /// User-starred model identifiers (`harness/model` or model id).
    pub favorite_models: Vec<String>,
    /// Last recorded window size.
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
        let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(bytes) else {
            return Self::default();
        };
        let version = root
            .get("version")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(PREFS_VERSION);
        let sidebar_width = positive_f32(&root, "sidebarWidth");
        let sidebar_open = root.get("sidebarOpen").and_then(Value::as_bool);
        let inspector_width = positive_f32(&root, "inspectorWidth");
        let inspector_open = root.get("inspectorOpen").and_then(Value::as_bool);
        let collapsed_shelves = root
            .get("collapsedShelves")
            .and_then(Value::as_array)
            .map_or_else(default_collapsed_shelves, |items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            });
        let favorite_models = string_vec(&root, "favoriteModels");
        let window = parse_window(&root);
        Self {
            version,
            sidebar_width,
            sidebar_open,
            inspector_width,
            inspector_open,
            collapsed_shelves,
            favorite_models,
            window,
        }
    }

    /// Serializes preferences deterministically with the current schema
    /// version.
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut root = Map::new();
        root.insert("version".into(), json!(PREFS_VERSION));
        if let Some(width) = self.sidebar_width.filter(|w| w.is_finite() && *w > 0.0) {
            root.insert("sidebarWidth".into(), json!(width));
        }
        if let Some(open) = self.sidebar_open {
            root.insert("sidebarOpen".into(), json!(open));
        }
        if let Some(width) = self.inspector_width.filter(|w| w.is_finite() && *w > 0.0) {
            root.insert("inspectorWidth".into(), json!(width));
        }
        if let Some(open) = self.inspector_open {
            root.insert("inspectorOpen".into(), json!(open));
        }
        let collapsed_shelves: Vec<&str> =
            self.collapsed_shelves.iter().map(String::as_str).collect();
        root.insert("collapsedShelves".into(), json!(collapsed_shelves));
        if !self.favorite_models.is_empty() {
            root.insert("favoriteModels".into(), json!(&self.favorite_models));
        }
        if let Some(window) = self.window.filter(|w| {
            w.width.is_finite() && w.height.is_finite() && w.width > 0.0 && w.height > 0.0
        }) {
            root.insert(
                "window".into(),
                json!({ "width": window.width, "height": window.height }),
            );
        }
        Value::Object(root).to_string()
    }
}

fn positive_f32(root: &Map<String, Value>, key: &str) -> Option<f32> {
    let raw = root.get(key)?.as_f64()?;
    #[expect(
        clippy::cast_possible_truncation,
        reason = "UI layout dimensions in points fit safely in f32"
    )]
    let value = raw as f32;
    (value.is_finite() && value > 0.0).then_some(value)
}

fn string_vec(root: &Map<String, Value>, key: &str) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for item in root
        .get(key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        if seen.insert(item) {
            out.push(item.to_owned());
        }
    }
    out
}

fn parse_window(root: &Map<String, Value>) -> Option<WindowGeometry> {
    let obj = root.get("window")?.as_object()?;
    let width = positive_f32(obj, "width")?;
    let height = positive_f32(obj, "height")?;
    Some(WindowGeometry { width, height })
}
