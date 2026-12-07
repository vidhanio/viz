//! Design tokens and base16 theme derivation for `viz-desktop`.
//!
//! Every colour role derives deterministically from the configured base16
//! scheme (`base00`–`base0F`) with Oklab contrast floors and strictly flat
//! surfaces framed by crisp `1px` hairlines — never drop shadows, blur, or
//! glow. Views consume spacing, radii, typography, and colours through this
//! module and [`crate::ui`].

mod palette;
mod scheme;
mod tokens;
mod typography;

use std::sync::OnceLock;

use rune::{Color, HelpLook, Shadow, TextStyle};
use rune_kit::{
    Kit, MarkdownStyle, Palette, PaletteFocus, PaletteSeed, StateColors, syntax::SyntaxTheme,
};
use serde::Deserialize;

pub use self::tokens::{
    CARD_INSET, CHAT_CONTENT_MAX_WIDTH, CHAT_LANE_PADDING_X, COMPOSER_DRAWER_INSET,
    COMPOSER_DRAWER_OVERLAP, DIALOG_INSET, DOT, EMPTY_TOP, EMPTY_WIDTH, HAIRLINE, ICON, ICON_MD,
    ICON_SMALL, MODEL_PICKER_BODY_HEIGHT, MODEL_PICKER_OPTIONS_WIDTH, MODEL_PICKER_RAIL_WIDTH,
    PALETTE_WIDTH, RADIUS_CARD, RADIUS_CONTROL, RADIUS_PILL, RADIUS_SM, RADIUS_SURFACE, RADIUS_XS,
    READING_INSET, READING_WIDTH, S2, S4, S6, S8, S10, S12, S14, S16, S20, S24, S28, S32, S40, S44,
    SIDEBAR_INSET, SIDEBAR_PAD, Size, TOOLBAR_HEIGHT, TOOLBAR_PAD, squircle_radius,
};
use self::{
    palette::{contrast, legible, over, reach, shift_lightness},
    scheme::{DEFAULT_DARK, DEFAULT_LIGHT, Scheme},
    typography::{SyntaxInks, Typography},
};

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

/// Resolved base16 palette, typography scale, and `rune-kit` configurations for
/// one appearance (dark or light).
#[derive(Debug)]
pub struct Theme {
    /// Primary `rune-kit` theme tokens.
    #[expect(
        clippy::min_ident_chars,
        reason = "public field name is part of the theme API consumed by viz-desktop"
    )]
    pub k: Kit,
    /// `k` with square main-pane corners for flush `SplitView` layouts.
    pub shell: Kit,
    /// `k` for flat opaque overlays (borderless in dark mode, hairline in
    /// light).
    pub overlay: Kit,
    /// Main timeline and home backdrop (`base00`).
    pub canvas: Color,
    /// Cards, composer shell, code blocks, and changed-files frames (`base01`).
    pub surface: Color,
    /// Quiet inset well for provider rail, segmented tracks, and filter wells.
    pub surface_recessed: Color,
    /// Opaque flat elevated surface for popovers, menus, dialogs, and palette.
    pub surface_raised: Color,
    /// Second elevation step for popovers stacked directly over another raised
    /// overlay (such as a submenu or nested access picker) without a border.
    pub surface_nested: Color,
    /// Tucked composer drawer surface behind the composer hairline.
    pub surface_drawer: Color,
    /// Recessed fill for inline chips, `<Kbd>` caps, and subtle badges.
    pub chip_fill: Color,
    /// Quiet wash behind user message bubbles.
    pub mine: Color,
    /// Translucent modal dialog and command palette backdrop scrim.
    pub scrim: Color,
    /// Resting hover wash for ghost buttons, rows, and cards.
    pub hover_wash: Color,
    /// Highlighted row fill for active menus, comboboxes, palette, and threads.
    pub selected: Color,
    /// Subtle fill for a selected row when not hovered.
    pub selected_subtle: Color,
    /// Pointer-down wash for active controls.
    pub pressed_wash: Color,
    /// Subtle structural divider and pane-edge hairline.
    pub hairline: Color,
    /// Standard `1px` border for outline buttons, inputs, and code blocks.
    pub border_control: Color,
    /// Emphasized `1px` border for hovered outline controls and active inputs.
    pub border_strong: Color,
    /// Muted border colour for dashed empty slots.
    pub border_dashed: Color,
    /// Primary body and UI copy (`>= 5.5:1` contrast).
    pub text: Color,
    /// Emphasized headings, active titles, and dialog titles (`>= 5.5:1`).
    pub text_strong: Color,
    /// Secondary labels for work-log entries and details rows (`>= 5.2:1`).
    pub text_secondary: Color,
    /// Muted subtitles, project names, branches, and timestamps (`>= 5.2:1`).
    pub muted: Color,
    /// Faint hints, placeholders, resting chevrons, and empty copy (`>=
    /// 4.5:1`).
    pub faint: Color,
    /// Resting muted icon ink (`>= 4.5:1`).
    pub icon_muted: Color,
    /// Primary interactive accent (`base0D`, `>= 3.0:1` fill).
    pub accent: Color,
    /// Text-grade accent (`base0D`, `>= 4.5:1`) for links and highlights.
    pub accent_text: Color,
    /// High-contrast ink over filled `accent` controls.
    pub on_accent: Color,
    /// Steer mode, `$skill` chips, and extra-high effort accent (`base09`).
    pub steer: Color,
    /// High-contrast ink over filled `steer` controls.
    ///
    /// The Steer button drew `on_accent` over the `steer` fill; on schemes
    /// whose `base09` and `base0D` sit on opposite sides of mid-lightness
    /// the glyph fell below legible contrast.
    pub on_steer: Color,
    /// Remote environment badge accent (`base0C`).
    pub remote: Color,
    /// Informational banner, question drawer, and `@file` chip accent
    /// (`base0C`).
    pub info: Color,
    /// Delegated subagent threads, merged PRs, and `/command` accents
    /// (`base0E`).
    pub delegated: Color,
    /// Destructive actions, errors, stop CTA, and `-N` diff stats (`base08`).
    pub danger: Color,
    /// High-contrast ink over filled `danger` controls.
    pub on_danger: Color,
    /// Positive statuses, open PRs, and `+N` diff stats (`base0B`).
    pub success: Color,
    /// Pending approvals, favourites star, and warnings (`base0A`).
    pub warning: Color,
    /// Added diff line background wash.
    pub added: Color,
    /// Added diff inline word-change wash.
    pub added_word: Color,
    /// Removed diff line background wash.
    pub removed: Color,
    /// Removed diff inline word-change wash.
    pub removed_word: Color,
    /// Nine scheme-harmonized, contrast-verified colours for project monograms.
    pub project_palette: [Color; 9],
    /// Syntax highlighting palette for fenced code blocks and diffs.
    pub syntax: SyntaxTheme,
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

/// `[desktop.theme]` in `config.toml`: a base16 scheme per appearance, by
/// built-in name, inline `colors`, or a scheme `file`.
#[derive(Debug, Default, Deserialize)]
#[serde(transparent)]
pub struct ThemeConfig(toml::Table);

static THEMES: OnceLock<(Theme, Option<Theme>)> = OnceLock::new();

/// Builds both appearances from `config`, once, before the window opens.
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
    let mut errors: Vec<_> = config
        .0
        .keys()
        .filter(|key| !matches!(key.as_str(), "dark" | "light"))
        .map(|key| format!("theme.{key}: unknown key; expected dark or light"))
        .collect();
    let mut side = |key: &str, default: &str| {
        config.0.get(key).map_or_else(
            || Scheme::default_builtin(default),
            |value| {
                Scheme::from_config(value).unwrap_or_else(|error| {
                    errors.push(format!("theme.{key}: {error}"));
                    Scheme::default_builtin(default)
                })
            },
        )
    };
    let [dark, light] = [side("dark", DEFAULT_DARK), side("light", DEFAULT_LIGHT)];
    _ = THEMES.set((Theme::from_scheme(&dark), Some(Theme::from_scheme(&light))));
    (!errors.is_empty()).then(|| errors.join("\n"))
}

impl Theme {
    /// Builds a complete flat, hairline [`Theme`] strictly from `scheme`'s 16
    /// slots.
    #[expect(
        clippy::too_many_lines,
        reason = "single-pass derivation keeps surface contrast surfaces and kit tokens aligned"
    )]
    pub(super) fn from_scheme(scheme: &Scheme) -> Self {
        let base = scheme.base;
        let (background, surface, wash) = (base[0x0], base[0x1], base[0x2]);
        let dark = base[0x5].luminance() > background.luminance();
        let by_luminance =
            |left: &Color, right: &Color| left.luminance().total_cmp(&right.luminance());
        let lightest = base[..8]
            .iter()
            .copied()
            .max_by(by_luminance)
            .unwrap_or(background);
        let darkest = base[..8]
            .iter()
            .copied()
            .min_by(by_luminance)
            .unwrap_or(background);

        let sidebar = if dark {
            if surface.luminance() > background.luminance() {
                shift_lightness(background, -0.015)
            } else {
                surface
            }
        } else if surface.luminance() > background.luminance() {
            over(background, wash, reach(background, wash, 0.024))
        } else {
            surface
        };

        let surface_recessed = if dark {
            over(background, surface, 0.60)
        } else {
            over(background, wash, reach(background, wash, 0.032))
        };
        let surface_drawer = over(background, surface, 0.85);
        let interactive = wash.mix(base[0x5], 0.35);
        let tint = |step: f32| {
            interactive.alpha(
                reach(background, interactive, step)
                    .max(reach(surface, interactive, step))
                    .max(reach(sidebar, interactive, step)),
            )
        };
        let hover_wash = tint(0.030);
        let selected_subtle = tint(0.040);
        let selected = tint(0.055);
        let pressed_wash = tint(0.065);
        let mine = over(
            background,
            wash,
            reach(background, wash, if dark { 0.038 } else { 0.032 }),
        );
        let chip_fill = if dark {
            over(surface, wash, 0.35)
        } else {
            over(background, wash, reach(background, wash, 0.028))
        };
        let overlay_fill = if dark {
            over(surface, wash, reach(surface, wash, 0.045))
        } else {
            lightest
        };
        let surface_nested = if dark {
            shift_lightness(overlay_fill, 0.045)
        } else {
            lightest
        };
        let scrim = darkest.alpha(if dark { 0.50 } else { 0.32 });

        let surfaces = [
            background,
            surface,
            surface_recessed,
            mine,
            overlay_fill,
            surface_nested,
            over(background, interactive, selected.a),
            over(surface, interactive, selected.a),
            over(sidebar, interactive, selected.a),
            over(overlay_fill, interactive, selected.a),
            over(surface_nested, interactive, selected.a),
        ];
        let legible_on = |color: Color, min: f32| legible(color, &surfaces, dark, min);
        let text = legible_on(base[0x5], 5.5);
        let chroma = |color: Color| {
            let [_, chroma_a, chroma_b, _] = color.to_oklab();
            chroma_a.hypot(chroma_b)
        };
        let strong_base = if chroma(base[0x6]) > 0.04
            || contrast(base[0x6], background) <= contrast(text, background)
        {
            shift_lightness(text, if dark { 0.08 } else { -0.08 })
        } else {
            base[0x6]
        };
        let text_strong = legible_on(strong_base, 5.5);
        let text_secondary = legible_on(base[0x5].mix(base[0x4], 0.35), 5.2);
        let muted = legible_on(base[0x4], 5.2);
        let faint = legible_on(base[0x3], 4.5);
        let icon_muted = faint;

        let accent = legible_on(base[0xD], 3.0);
        let accent_text = legible_on(base[0xD], 4.5);
        let steer = legible_on(base[0x9], 4.5);
        let readable_on = |fill: Color| {
            [background, base[0x7], lightest, darkest]
                .into_iter()
                .max_by(|left, right| contrast(*left, fill).total_cmp(&contrast(*right, fill)))
                .unwrap_or(background)
        };
        let on_accent = readable_on(accent);
        let on_steer = readable_on(steer);
        let (danger, warning, success, info, delegated) = (
            legible_on(base[0x8], 4.5),
            legible_on(base[0xA], 4.5),
            legible_on(base[0xB], 4.5),
            legible_on(base[0xC], 4.5),
            legible_on(base[0xE], 4.5),
        );
        let on_danger = readable_on(danger);

        let project_palette = [
            legible_on(base[0xD], 4.5),
            legible_on(base[0xB], 4.5),
            legible_on(base[0xE], 4.5),
            legible_on(base[0x9], 4.5),
            legible_on(base[0xC], 4.5),
            legible_on(base[0x8], 4.5),
            legible_on(base[0xA], 4.5),
            legible_on(base[0xF], 4.5),
            muted,
        ];

        let mut kit = Kit::from_palette_focus(
            PaletteSeed {
                bg: background,
                fg: text,
                accent,
            },
            PaletteFocus::Accent,
        );
        let translucent = |opacity: f32| kit.alpha(text, opacity);
        let hairline = translucent(if dark { 0.11 } else { 0.12 });
        let border_control = translucent(if dark { 0.15 } else { 0.17 });
        let border_strong = translucent(0.24);
        let border_dashed = muted.alpha(0.45);
        // `rune_kit::popover::raised` and `Menu` paint overlay frames with
        // `k.alpha(c.std_border, 0.5)`, which replaces alpha rather than
        // multiplying it. Passing a translucent ink color (`text.alpha(0.16)`)
        // turned dark-mode popover borders into 50% bright white, so these
        // border tokens must be opaque composites.
        let solid_hairline = over(surface, text, if dark { 0.11 } else { 0.12 });
        let solid_border_control = over(surface, text, if dark { 0.16 } else { 0.18 });
        let solid_border_strong = over(surface, text, 0.24);
        let solid_border_overlay = over(overlay_fill, text, if dark { 0.26 } else { 0.28 });
        let state_colors = |foreground: Color| StateColors {
            bg: surface.mix(foreground, 0.12),
            fg: foreground,
            border: surface.mix(foreground, 0.35),
            icon: foreground,
        };
        kit.c = Palette {
            page: background,
            bg_base: background,
            bg_deep: sidebar,
            layer_01: surface,
            layer_02: mine,
            layer_03: chip_fill,
            layer_04: mine,
            bg_inverse: text,
            bg_contrast: text,
            bg_button_neutral: chip_fill,
            bg_icon_button_contrast: accent,
            bg_accent: accent,
            submit_highlight: on_accent.alpha(0.0),
            submit_hover: on_accent.alpha(0.14),
            submit_fg: on_accent,
            submit_icon: on_accent,
            text_base: text,
            text_muted: muted,
            text_faint: faint,
            text_inverse: background,
            text_contrast: background,
            text_accent: accent_text,
            icon_base: text,
            icon_muted: muted,
            icon_faint: faint,
            icon_inverse: background,
            icon_contrast: background,
            icon_accent: accent_text,
            border_muted: solid_hairline,
            border_base: solid_border_control,
            border_strong: solid_border_strong,
            border_focus: accent,
            hover: hover_wash,
            pressed: pressed_wash,
            contrast_hover: background.alpha(0.10),
            contrast_pressed: background.alpha(0.20),
            scrim,
            depth_top: lightest,
            depth_bottom: lightest.alpha(0.0),
            white: lightest,
            black: darkest,
            knob: text,
            knob_on: on_accent,
            success: state_colors(success),
            warning: state_colors(warning),
            danger: state_colors(danger),
            info: state_colors(info),
            surface_base: mine,
            surface_weak: surface,
            surface_hover: hover_wash,
            surface_raised: surface,
            surface_raised_base: surface,
            surface_raised_hover: hover_wash,
            surface_float: text,
            surface_disabled: surface_recessed,
            border_weak: solid_hairline,
            border_hover: solid_border_strong,
            border_active: solid_border_strong,
            border_disabled: solid_hairline,
            text_strong,
            text_weak: muted,
            text_invert_strong: background,
            icon_weaker: faint,
            std_border: solid_border_control,
            std_icon: muted,
            std_icon_invert: background,
            std_icon_strong: text_strong,
            std_text: muted,
        };

        let added = over(background, success, if dark { 0.14 } else { 0.12 });
        let added_word = over(background, success, if dark { 0.28 } else { 0.24 });
        let removed = over(background, danger, if dark { 0.14 } else { 0.12 });
        let removed_word = over(background, danger, if dark { 0.28 } else { 0.24 });
        let syntax = Typography::syntax(
            &kit,
            scheme,
            &[background, surface, added_word, removed_word],
            dark,
            &SyntaxInks {
                text,
                muted,
                faint,
                success,
                danger,
            },
        );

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
            color: border_control,
            ..Shadow::default()
        };
        let neutral_ring = Shadow {
            spread: HAIRLINE,
            color: hairline,
            inset: true,
            ..Shadow::default()
        };
        kit.elevation = rune_kit::Elevation::default().with_input(vec![input_ring]);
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
        overlay.c.layer_01 = overlay_fill;
        overlay.c.surface_raised = overlay_fill;
        overlay.c.hover = selected;
        overlay.c.surface_raised_hover = hover_wash;
        overlay.c.std_border = solid_border_overlay;

        Self {
            shell,
            overlay,
            canvas: background,
            surface,
            surface_recessed,
            surface_raised: overlay_fill,
            surface_nested,
            surface_drawer,
            chip_fill,
            mine,
            scrim,
            hover_wash,
            selected,
            selected_subtle,
            pressed_wash,
            hairline,
            border_control,
            border_strong,
            border_dashed,
            text,
            text_strong,
            text_secondary,
            muted,
            faint,
            icon_muted,
            accent,
            accent_text,
            on_accent,
            steer,
            on_steer,
            remote: info,
            info,
            delegated,
            danger,
            on_danger,
            success,
            warning,
            added,
            added_word,
            removed,
            removed_word,
            project_palette,
            syntax,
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
            k: kit,
        }
    }

    /// Active theme for the window's appearance (`dark` vs `light`).
    pub fn get(dark: bool) -> &'static Self {
        let (night, day) = THEMES.get_or_init(|| {
            (
                Self::from_scheme(&Scheme::default_builtin(DEFAULT_DARK)),
                Some(Self::from_scheme(&Scheme::default_builtin(DEFAULT_LIGHT))),
            )
        });
        if dark {
            night
        } else {
            day.as_ref().unwrap_or(night)
        }
    }

    /// Flat base16 tooltip appearance built via `rune_kit::TooltipStyle` for
    /// `Cx::help_look`.
    #[must_use]
    pub fn help_look(&self) -> HelpLook {
        rune_kit::TooltipStyle::from_kit(&self.overlay, rune_kit::TooltipAppearance::Compact)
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
        MarkdownStyle::from_kit(&self.k)
            .body_font(self.body)
            .heading_font(1, heading(19.0, 28.0))
            .heading_font(2, heading(16.0, 24.0))
            .heading_font(3, heading(14.0, 22.0))
            .code_block_font(TextStyle {
                line_height: 19.0,
                ..self.mono
            })
            .code_block(self.surface, self.border_control)
            .syntax_theme(self.syntax)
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
