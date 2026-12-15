//! Base16 schemes: the built-in set, inline colors, and scheme files in
//! tinted-theming's YAML format.
//!
//! The built-ins are vendored, unmodified, from
//! <https://github.com/tinted-theming/schemes> (`base16/`, commit `1bd5ad4`,
//! MIT: `themes/LICENSE`) and compiled in. To add one, copy its YAML into
//! `crates/viz-client/themes/` and list its file name below.

use std::{collections::BTreeMap, path::Path};

use serde::Deserialize;

use super::{Appearance, Rgba};

macro_rules! builtins {
    ($($slug:literal),* $(,)?) => {
        /// (name, YAML) of every built-in scheme; the name is the file's stem.
        const BUILTINS: &[(&str, &str)] =
            &[$(($slug, include_str!(concat!("../../themes/", $slug, ".yaml")))),*];
    };
}

builtins![
    "ayu-dark",
    "ayu-light",
    "catppuccin-latte",
    "catppuccin-mocha",
    "dracula",
    "everforest",
    "everforest-light-medium",
    "github",
    "github-dark",
    "gruvbox-dark",
    "gruvbox-light",
    "kanagawa",
    "nord",
    "nord-light",
    "one-light",
    "onedark",
    "rose-pine",
    "rose-pine-dawn",
    "solarized-dark",
    "solarized-light",
    "tokyo-night-dark",
    "tokyo-night-light",
    "tomorrow",
    "tomorrow-night",
];

/// A base16 scheme: sixteen opaque colors, `base[0x0]` through `base[0xF]`.
#[derive(Debug, Clone, PartialEq)]
pub struct Scheme {
    base: [Rgba; 16],
}

/// A tinted-theming scheme file. Base24 files work too: their extra colors
/// are ignored.
#[derive(Deserialize)]
struct SchemeFile {
    system: Option<String>,
    palette: BTreeMap<String, String>,
}

impl Scheme {
    /// A scheme from sixteen colors; alpha is dropped, since a scheme is
    /// opaque.
    #[must_use]
    pub fn new(base: [Rgba; 16]) -> Self {
        Self {
            base: base.map(|color| color.alpha(1.0)),
        }
    }

    /// `base[0x0]` through `base[0xF]`.
    #[must_use]
    pub const fn base(&self) -> &[Rgba; 16] {
        &self.base
    }

    /// The built-in default for an appearance.
    ///
    /// # Panics
    /// Never: the defaults are compiled in.
    #[must_use]
    pub fn default_for(appearance: Appearance) -> Self {
        let name = match appearance {
            Appearance::Dark => "github-dark",
            Appearance::Light => "github",
        };
        Self::builtin(name).expect("the compiled-in default schemes parse")
    }

    /// A built-in scheme by name.
    ///
    /// # Errors
    /// Returns a message naming the built-ins when `name` is not one.
    pub fn builtin(name: &str) -> Result<Self, String> {
        let (_, yaml) = BUILTINS
            .iter()
            .find(|(slug, _)| *slug == name)
            .ok_or_else(|| {
                let names: Vec<_> = BUILTINS.iter().map(|(slug, _)| *slug).collect();
                format!("unknown scheme \"{name}\"; built in: {}", names.join(", "))
            })?;
        Self::from_yaml(yaml)
    }

    /// A tinted-theming scheme file.
    ///
    /// # Errors
    /// Returns a message when the file cannot be read or is not a scheme.
    pub fn from_file(path: &Path) -> Result<Self, String> {
        let yaml = std::fs::read_to_string(path)
            .map_err(|error| format!("can’t read {}: {error}", path.display()))?;
        Self::from_yaml(&yaml).map_err(|error| format!("{}: {error}", path.display()))
    }

    fn from_yaml(yaml: &str) -> Result<Self, String> {
        let file: SchemeFile = serde_saphyr::from_str(yaml).map_err(|error| error.to_string())?;
        if let Some(system) = file.system
            && !matches!(system.as_str(), "base16" | "base24")
        {
            return Err(format!("\"{system}\" is not a base16 or base24 scheme"));
        }
        Self::from_colors(&file.palette)
    }

    /// `base00` through `base0F` as `#rrggbb` (the `#` optional, digits in
    /// either case); all sixteen are required, and base24's `base10` to
    /// `base17` are ignored.
    ///
    /// # Errors
    /// Returns a message naming an unknown key, a malformed color, or the
    /// missing keys.
    pub fn from_colors(colors: &BTreeMap<String, String>) -> Result<Self, String> {
        let mut base = [None; 16];
        for (key, value) in colors {
            let index = key
                .strip_prefix("base")
                .filter(|digits| digits.len() == 2)
                .and_then(|digits| usize::from_str_radix(digits, 16).ok());
            match index {
                Some(slot @ 0..16) => {
                    base[slot] =
                        Some(Rgba::from_hex(value).ok_or_else(|| {
                            format!("{key} = \"{value}\" is not a #rrggbb color")
                        })?);
                }
                Some(16..24) => {}
                _ => {
                    return Err(format!(
                        "unknown color \"{key}\"; expected base00 to base0F"
                    ));
                }
            }
        }
        let missing: Vec<_> = (0..16)
            .filter(|&slot| base[slot].is_none())
            .map(|slot| format!("base{slot:02X}"))
            .collect();
        if !missing.is_empty() {
            return Err(format!("missing {}", missing.join(", ")));
        }
        Ok(Self::new(base.map(|slot| slot.unwrap_or(Rgba::BLACK))))
    }

    /// Dark when the default foreground (`base05`) is lighter than the
    /// background (`base00`).
    #[must_use]
    pub fn appearance(&self) -> Appearance {
        if self.base[0x5].luminance() > self.base[0x0].luminance() {
            Appearance::Dark
        } else {
            Appearance::Light
        }
    }

    /// The lightest of the grayscale ramp `base00`–`base07`.
    #[must_use]
    pub fn lightest(&self) -> Rgba {
        self.ramp().max_by(by_luminance).unwrap_or(self.base[0x0])
    }

    /// The darkest of the grayscale ramp `base00`–`base07`.
    #[must_use]
    pub fn darkest(&self) -> Rgba {
        self.ramp().min_by(by_luminance).unwrap_or(self.base[0x0])
    }

    fn ramp(&self) -> impl Iterator<Item = Rgba> {
        self.base[..8].iter().copied()
    }
}

fn by_luminance(left: &Rgba, right: &Rgba) -> std::cmp::Ordering {
    left.luminance().total_cmp(&right.luminance())
}
