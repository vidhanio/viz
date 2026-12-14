//! Design tokens and the base16 theme for `viz-desktop`.
//!
//! Colors are `viz_config::theme::Roles`, derived from the configured base16
//! scheme with contrast floors, painted as they are, alpha included. Surfaces
//! are strictly flat and framed by crisp `1px` hairlines — never drop
//! shadows, blur, or glow. Views consume spacing, radii, typography, and
//! colors through this module and [`crate::ui`].

mod tokens;
mod typography;

use std::{ops::Deref, sync::OnceLock};

use rune::{Color, HelpLook, Shadow, TextStyle};
use rune_kit_core::{
    Kit, MarkdownStyle, Palette, PaletteFocus, PaletteSeed, StateColors, syntax::SyntaxTheme,
};
use viz_config::theme::{Appearance, Rgba, Roles, Scheme, ThemeConfig};

pub use self::tokens::{
    CARD_INSET, CHAT_CONTENT_MAX_WIDTH, CHAT_LANE_PADDING_X, COMPOSER_DRAWER_INSET,
    COMPOSER_DRAWER_OVERLAP, DIALOG_INSET, DOT, EMPTY_TOP, EMPTY_WIDTH, HAIRLINE, ICON, ICON_MD,
    ICON_SMALL, MODEL_PICKER_BODY_HEIGHT, MODEL_PICKER_OPTIONS_WIDTH, MODEL_PICKER_RAIL_WIDTH,
    PALETTE_WIDTH, RADIUS_CARD, RADIUS_CONTROL, RADIUS_PILL, RADIUS_SM, RADIUS_SURFACE, RADIUS_XS,
    READING_INSET, READING_WIDTH, S2, S4, S6, S8, S10, S12, S14, S16, S20, S24, S28, S32, S40, S44,
    SIDEBAR_INSET, SIDEBAR_PAD, Size, TOOLBAR_HEIGHT, TOOLBAR_PAD, squircle_radius,
};
use self::typography::Typography;

/// `AppSpec::families`: platform UI sans plus `"ui-monospace"`, nothing
/// bundled.
#[must_use]
pub fn families() -> (&'static str, &'static str) {
    use fontique::{Collection, CollectionOptions, GenericFamily};

    let mut system = Collection::new(CollectionOptions {
        shared: false,
        system_fonts: true,
    });
    let sans = [GenericFamily::SansSerif, GenericFamily::SystemUi]
        .into_iter()
        .find_map(|generic| system.generic_families(generic).next())
        .and_then(|id| system.family_name(id))
        .map_or("sans-serif", |name| name.to_owned().leak());
    (sans, "ui-monospace")
}

/// Resolved color roles, typography scale, and `rune-kit-core` configurations
/// for one appearance (dark or light). Dereferences to its color roles.
#[derive(Debug)]
pub struct Theme {
    /// Primary `rune-kit-core` theme tokens.
    pub kit: Kit,
    /// `kit` with square main-pane corners for flush `SplitView` layouts.
    pub shell: Kit,
    /// `kit` for flat opaque overlays (borderless in dark mode, hairline in
    /// light).
    pub overlay: Kit,
    /// Every color role, as `rune` colors.
    pub colors: Roles<Color>,
    /// Syntax highlighting for fenced code blocks and diffs.
    pub highlight: SyntaxTheme,
    /// Home screen hero headline (`30/36`, weight `400`).
    pub hero: TextStyle,
    /// Narrow viewport hero headline (`24/32`, weight `400`).
    pub hero_narrow: TextStyle,
    /// Header breadcrumb, card, and active row title (`14/20`, weight `600`).
    pub title: TextStyle,
    /// Assistant prose, user messages, and composer text (`14/22.75`, weight
    /// `400`).
    pub body: TextStyle,
    /// Standard UI controls, menus, and buttons (`14/20`, weight `400`).
    pub ui: TextStyle,
    /// Emphasized UI labels and active tabs (`14/20`, weight `520`).
    pub ui_medium: TextStyle,
    /// Dense sidebar thread titles and details card rows (`13/18`, weight
    /// `500`).
    pub panel_row: TextStyle,
    /// Metadata, descriptions, tooltips, and context strip (`12/16`, weight
    /// `400`).
    pub small: TextStyle,
    /// Section labels, pills, and compact button labels (`12/16`, weight
    /// `520`).
    pub small_medium: TextStyle,
    /// System dividers, micro controls, and hunk labels (`11/15`, weight
    /// `400`).
    pub micro: TextStyle,
    /// Emphasized micro labels (`11/15`, weight `500`).
    pub micro_medium: TextStyle,
    /// Code blocks, diffs, and inline code (`12/18`, tabular numerals).
    pub mono: TextStyle,
    /// Tool inspector output and diff stat counts (`11/16`, tabular numerals).
    pub mono_small: TextStyle,
    /// Compact tabular counts and keycaps (`10/14`, weight `450`).
    pub mono_micro: TextStyle,
}

impl Deref for Theme {
    type Target = Roles<Color>;

    fn deref(&self) -> &Roles<Color> {
        &self.colors
    }
}

static THEMES: OnceLock<(Theme, Option<Theme>)> = OnceLock::new();

/// Builds both appearances from `config`, once, before the window opens;
/// a side that fails to load falls back to its default and is reported.
pub fn install(config: &ThemeConfig, scene_theme: Option<&str>) -> Option<String> {
    if let Some(name) = scene_theme {
        match Scheme::builtin(name) {
            Ok(scheme) => {
                _ = THEMES.set((Theme::from_scheme(&scheme), None));
                return None;
            }
            Err(error) => return Some(format!("VIZ_SCENE_THEME: {error}")),
        }
    }
    let mut errors = Vec::new();
    let mut side = |appearance| {
        config.scheme(appearance).unwrap_or_else(|error| {
            errors.push(error);
            Scheme::default_for(appearance)
        })
    };
    let [dark, light] = [side(Appearance::Dark), side(Appearance::Light)];
    _ = THEMES.set((Theme::from_scheme(&dark), Some(Theme::from_scheme(&light))));
    (!errors.is_empty()).then(|| errors.join("\n"))
}

/// A role as a `rune` color: both are linear sRGB with straight alpha.
const fn paint(color: Rgba) -> Color {
    Color {
        r: color.red,
        g: color.green,
        b: color.blue,
        a: color.alpha,
    }
}

impl Theme {
    /// Builds the flat, hairline [`Theme`] for `scheme`.
    #[expect(
        clippy::too_many_lines,
        reason = "one pass maps every role onto the kit's palette"
    )]
    fn from_scheme(scheme: &Scheme) -> Self {
        let roles = Roles::derive(scheme);
        let dark = scheme.appearance() == Appearance::Dark;
        // `rune_kit_core::popover::raised` and `Menu` paint overlay frames with
        // `k.alpha(colors.std_border, 0.5)`, which replaces alpha rather than
        // multiplying it, so the kit's borders are opaque composites.
        let solid = |under: Rgba, opacity: f32| paint(under.over(roles.text, opacity));
        let solid_hairline = solid(roles.surface, if dark { 0.11 } else { 0.12 });
        let solid_border_control = solid(roles.surface, if dark { 0.16 } else { 0.18 });
        let solid_border_strong = solid(roles.surface, 0.24);
        let solid_border_overlay = solid(roles.surface_raised, if dark { 0.26 } else { 0.28 });
        let (lightest, darkest) = (paint(scheme.lightest()), paint(scheme.darkest()));
        let colors = roles.map(&paint);

        let mut kit = Kit::from_palette_focus(
            PaletteSeed {
                bg: colors.canvas,
                fg: colors.text,
                accent: colors.accent,
            },
            PaletteFocus::Accent,
        );
        let state_colors = |foreground: Color| StateColors {
            bg: colors.surface.mix(foreground, 0.12),
            fg: foreground,
            border: colors.surface.mix(foreground, 0.35),
            icon: foreground,
        };
        kit.c = Palette {
            page: colors.canvas,
            bg_base: colors.canvas,
            bg_deep: colors.sidebar,
            layer_01: colors.surface,
            layer_02: colors.mine,
            layer_03: colors.chip_fill,
            layer_04: colors.mine,
            bg_inverse: colors.text,
            bg_contrast: colors.text,
            bg_button_neutral: colors.chip_fill,
            bg_icon_button_contrast: colors.accent,
            bg_accent: colors.accent,
            submit_highlight: colors.on_accent.alpha(0.0),
            submit_hover: colors.on_accent.alpha(0.14),
            submit_fg: colors.on_accent,
            submit_icon: colors.on_accent,
            text_base: colors.text,
            text_muted: colors.muted,
            text_faint: colors.faint,
            text_inverse: colors.canvas,
            text_contrast: colors.canvas,
            text_accent: colors.accent_text,
            icon_base: colors.text,
            icon_muted: colors.muted,
            icon_faint: colors.faint,
            icon_inverse: colors.canvas,
            icon_contrast: colors.canvas,
            icon_accent: colors.accent_text,
            border_muted: solid_hairline,
            border_base: solid_border_control,
            border_strong: solid_border_strong,
            border_focus: colors.accent,
            hover: colors.hover_wash,
            pressed: colors.pressed_wash,
            contrast_hover: colors.canvas.alpha(0.10),
            contrast_pressed: colors.canvas.alpha(0.20),
            scrim: colors.scrim,
            depth_top: lightest,
            depth_bottom: lightest.alpha(0.0),
            white: lightest,
            black: darkest,
            knob: colors.text,
            knob_on: colors.on_accent,
            success: state_colors(colors.success),
            warning: state_colors(colors.warning),
            danger: state_colors(colors.danger),
            info: state_colors(colors.info),
            surface_base: colors.mine,
            surface_weak: colors.surface,
            surface_hover: colors.hover_wash,
            surface_raised: colors.surface,
            surface_raised_base: colors.surface,
            surface_raised_hover: colors.hover_wash,
            surface_float: colors.text,
            surface_disabled: colors.surface_recessed,
            border_weak: solid_hairline,
            border_hover: solid_border_strong,
            border_active: solid_border_strong,
            border_disabled: solid_hairline,
            text_strong: colors.text_strong,
            text_weak: colors.muted,
            text_invert_strong: colors.canvas,
            icon_weaker: colors.faint,
            std_border: solid_border_control,
            std_icon: colors.muted,
            std_icon_invert: colors.canvas,
            std_icon_strong: colors.text_strong,
            std_text: colors.muted,
        };
        let highlight = Typography::highlight(&kit, &colors.syntax);

        let typography = Typography::new(&mut kit);
        crate::ui::kit_glyphs(&mut kit.glyph);
        kit.radius.xs = RADIUS_SM;
        kit.radius.sm = RADIUS_SM;
        kit.radius.md = RADIUS_CONTROL;
        kit.radius.lg = RADIUS_CONTROL;
        kit.radius.xl = Size::Large.radius();
        kit.motion.control = crate::motion::QUICK;
        kit.motion.overlay = crate::motion::SNAP;
        kit.motion.disclosure = crate::motion::SETTLE;
        let input_ring = Shadow {
            spread: HAIRLINE,
            color: colors.border_control,
            ..Shadow::default()
        };
        let neutral_ring = Shadow {
            spread: HAIRLINE,
            color: colors.hairline,
            inset: true,
            ..Shadow::default()
        };
        kit.elevation = rune_kit_core::Elevation::default().with_input(vec![input_ring]);
        kit.elevation.button_neutral = vec![neutral_ring];
        kit.elevation.button_contrast = Vec::new();
        kit.elevation.raised = Vec::new();
        kit.elevation.elements = Vec::new();
        kit.elevation.floating = Vec::new();
        kit.elevation.md = Vec::new();
        kit.elevation.overlay = Vec::new();

        let mut shell = kit.clone();
        shell.radius.lg = 0.0;

        let mut overlay = kit.clone();
        overlay.c.layer_01 = colors.surface_raised;
        overlay.c.surface_raised = colors.surface_raised;
        overlay.c.hover = colors.selected;
        overlay.c.surface_raised_hover = colors.hover_wash;
        overlay.c.std_border = solid_border_overlay;

        Self {
            shell,
            overlay,
            highlight,
            hero: typography.hero,
            hero_narrow: typography.hero_narrow,
            title: typography.title,
            body: typography.body,
            ui: typography.ui,
            ui_medium: typography.ui_medium,
            panel_row: typography.panel_row,
            small: typography.small,
            small_medium: typography.small_medium,
            micro: typography.micro,
            micro_medium: typography.micro_medium,
            mono: typography.mono,
            mono_small: typography.mono_small,
            mono_micro: typography.mono_micro,
            colors,
            kit,
        }
    }

    /// Active theme for the window's appearance (`dark` vs `light`).
    pub fn get(dark: bool) -> &'static Self {
        let (night, day) = THEMES.get_or_init(|| {
            (
                Self::from_scheme(&Scheme::default_for(Appearance::Dark)),
                Some(Self::from_scheme(&Scheme::default_for(Appearance::Light))),
            )
        });
        if dark {
            night
        } else {
            day.as_ref().unwrap_or(night)
        }
    }

    /// Flat base16 tooltip appearance built via `rune_kit_core::TooltipStyle`
    /// for `Cx::help_look`.
    #[must_use]
    pub fn help_look(&self) -> HelpLook {
        rune_kit_core::TooltipStyle::from_kit(
            &self.overlay,
            rune_kit_core::TooltipAppearance::Compact,
        )
        .radius(RADIUS_SM)
        .font(self.small)
        .help_look()
    }

    /// Assistant prose typography and flat code block styling.
    #[must_use]
    pub fn markdown(&self) -> MarkdownStyle {
        let heading = |size: f32, lh: f32| TextStyle {
            size,
            weight: 600.0,
            line_height: lh,
            ..self.body
        };
        MarkdownStyle::from_kit(&self.kit)
            .body_font(self.body)
            .heading_font(1, heading(19.0, 28.0))
            .heading_font(2, heading(16.0, 24.0))
            .heading_font(3, heading(14.0, 22.0))
            .code_block_font(TextStyle {
                line_height: 19.0,
                ..self.mono
            })
            .code_block(self.surface, self.border_control)
            .syntax_theme(self.highlight)
            .code_block_padding(CARD_INSET, CARD_INSET)
            .inline_code_font(0.86, 400.0)
            .code_margin(S12, S16)
            .quote_rule(self.hairline)
            .rule(self.hairline)
            .link(self.accent_text)
            .strong_weight(600.0)
            .list(S24, S6)
    }
}

/// Formats milliseconds as `320ms`, `4.2s`, or `2m 5s`.
#[expect(
    clippy::cast_precision_loss,
    reason = "durations are shown to one decimal"
)]
#[must_use]
pub fn duration(ms: u64) -> String {
    match ms {
        0..1_000 => format!("{ms}ms"),
        1_000..60_000 => format!("{:.1}s", ms as f64 / 1e3),
        _ => format!("{}m {}s", ms / 60_000, ms % 60_000 / 1_000),
    }
}

/// Progress fraction drawn at UI precision without losing range for token
/// counts.
#[must_use]
pub fn fraction(used: u64, size: u64) -> f32 {
    const STEPS: u16 = 1_000;
    let steps =
        u16::try_from(u128::from(used.min(size)) * u128::from(STEPS) / u128::from(size.max(1)))
            .unwrap_or_default();
    f32::from(steps) / f32::from(STEPS)
}
