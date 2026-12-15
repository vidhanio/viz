//! The clients' shared base16 theme.
//!
//! `[client.theme]` picks a scheme per appearance, and [`Roles::derive`]
//! turns a scheme into every color a client paints. The desktop paints roles as
//! they are, alpha included; the terminal client flattens translucent roles
//! over the canvas and reduces them to the terminal's color depth.

mod color;
mod roles;
mod scheme;

use std::path::PathBuf;

use serde::Deserialize;

pub use self::{
    color::{Rgba, Toward},
    roles::{GRAPHIC, LEGIBLE, Roles, SECONDARY, Syntax, TEXT},
    scheme::Scheme,
};
/// Whether a client is showing light text on a dark ground, or the reverse.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appearance {
    Dark,
    Light,
}

/// `[client.theme]`: a base16 scheme for each appearance; a client follows
/// the system's (the desktop) or the terminal background's (the TUI).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ThemeConfig {
    /// Defaults to `github-dark`.
    pub dark: Option<SchemeSource>,
    /// Defaults to `github`.
    pub light: Option<SchemeSource>,
}

/// One appearance's scheme: a built-in name, an inline `{ colors = { … } }`
/// table, or a `{ file = "…" }` in tinted-theming YAML, read when a client
/// starts.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(try_from = "toml::Value")]
pub enum SchemeSource {
    Scheme(Box<Scheme>),
    File(PathBuf),
}

impl TryFrom<toml::Value> for SchemeSource {
    type Error = String;

    fn try_from(value: toml::Value) -> Result<Self, String> {
        let table = match value {
            toml::Value::String(name) => return Scheme::builtin(&name).map(Self::inline),
            toml::Value::Table(table) => table,
            toml::Value::Integer(_)
            | toml::Value::Float(_)
            | toml::Value::Boolean(_)
            | toml::Value::Datetime(_)
            | toml::Value::Array(_) => {
                return Err("expected a scheme name, or a table with colors or file".into());
            }
        };
        if let Some(key) = table
            .keys()
            .find(|key| !matches!(key.as_str(), "colors" | "file"))
        {
            return Err(format!("unknown key \"{key}\"; expected colors or file"));
        }
        match (table.get("colors"), table.get("file")) {
            (Some(colors), None) => {
                let colors = colors.clone().try_into().map_err(|error| {
                    format!("colors: expected base00 to base0F as \"#rrggbb\" strings: {error}")
                })?;
                Scheme::from_colors(&colors)
                    .map(Self::inline)
                    .map_err(|error| format!("colors: {error}"))
            }
            (None, Some(toml::Value::String(path))) => {
                let expanded = match (path.strip_prefix("~/"), std::env::var_os("HOME")) {
                    (Some(rest), Some(home)) if !home.is_empty() => PathBuf::from(home).join(rest),
                    _ => PathBuf::from(path),
                };
                Ok(Self::File(expanded))
            }
            (None, Some(_)) => Err("file: expected a path".into()),
            (Some(_), Some(_)) => Err("set colors or file, not both".into()),
            (None, None) => Err("expected colors or file".into()),
        }
    }
}

impl SchemeSource {
    fn inline(scheme: Scheme) -> Self {
        Self::Scheme(Box::new(scheme))
    }

    /// The scheme, reading it from its file if it has one.
    ///
    /// # Errors
    /// Returns a message when the file cannot be read or is not a scheme.
    pub fn load(&self) -> Result<Scheme, String> {
        match self {
            Self::Scheme(scheme) => Ok(Scheme::clone(scheme)),
            Self::File(path) => Scheme::from_file(path),
        }
    }
}

impl ThemeConfig {
    /// The scheme for `appearance`, or its default when none is set.
    ///
    /// # Errors
    /// Returns a message, naming the key, when the configured file cannot be
    /// loaded.
    pub fn scheme(&self, appearance: Appearance) -> Result<Scheme, String> {
        let (key, source) = match appearance {
            Appearance::Dark => ("dark", &self.dark),
            Appearance::Light => ("light", &self.light),
        };
        source.as_ref().map_or_else(
            || Ok(Scheme::default_for(appearance)),
            |source| {
                source
                    .load()
                    .map_err(|error| format!("[client.theme] {key}: {error}"))
            },
        )
    }
}
