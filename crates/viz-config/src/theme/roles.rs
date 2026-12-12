//! Semantic color roles derived from a base16 scheme.
//!
//! Every role is a pure function of the scheme's sixteen slots. Surfaces stay
//! flat: lightness steps and translucent washes over `base00`–`base02`.
//! Foreground roles then move away from every background they are drawn on
//! until they meet their contrast floor ([`Rgba::legible`]). Before that,
//! [`Roles::derive`] caps how far the backgrounds may drift toward the
//! foreground's side, so every floor is reachable on any scheme.

use super::{Appearance, Rgba, Scheme, Toward, color::bisect};

/// Contrast floor of body text and titles.
pub const TEXT: f32 = 5.5;
/// Contrast floor of secondary labels and muted copy.
pub const SECONDARY: f32 = 5.2;
/// Contrast floor of hints, status, accent text, and syntax.
pub const LEGIBLE: f32 = 4.5;
/// Contrast floor of the accent as a control fill and focus ring.
pub const GRAPHIC: f32 = 3.0;

macro_rules! roles {
    ($(#[$meta:meta])* pub struct $name:ident<C> {
        $($(#[$doc:meta])* $field:ident,)*
        $(; $($(#[$group_doc:meta])* $group:ident: $group_type:ty,)*)?
    }) => {
        $(#[$meta])*
        pub struct $name<C> {
            $($(#[$doc])* pub $field: C,)*
            $($($(#[$group_doc])* pub $group: $group_type,)*)?
        }

        impl<C> $name<C> {
            /// Converts every role, as each client paints colors its own way.
            pub fn map<D>(self, convert: &impl Fn(C) -> D) -> $name<D> {
                $name {
                    $($field: convert(self.$field),)*
                    $($($group: self.$group.map(convert),)*)?
                }
            }
        }
    };
}

roles! {
    /// Ink for syntax-highlighted code, each at least [`LEGIBLE`] on code
    /// surfaces and diff word washes.
    #[derive(Debug, Clone, Copy)]
    pub struct Syntax<C> {
        /// Keywords (`base0E`).
        keyword,
        /// Strings (`base0B`).
        string,
        /// Numbers and attributes (`base09`).
        constant,
        /// Comments (`faint`).
        comment,
        /// Types (`base0A`).
        type_name,
        /// Functions, headings, and links (`base0D`).
        function,
        /// Properties (`base08`).
        property,
        /// Punctuation and operators (`muted`).
        punctuation,
        /// Inserted lines (`success`).
        inserted,
        /// Deleted lines (`danger`).
        deleted,
        /// Variables and parameters (`text`).
        plain,
        /// Regular expressions (`base0C`).
        regex,
    }
}

roles! {
    /// Every color a client paints. Translucent roles keep their alpha; a
    /// client that cannot blend flattens them over [`Roles::canvas`].
    #[derive(Debug, Clone)]
    pub struct Roles<C> {
        /// Main timeline and home backdrop (`base00`).
        canvas,
        /// Sidebar backdrop, a step off the canvas.
        sidebar,
        /// Cards, composer shell, code blocks, and changed-files frames
        /// (`base01`).
        surface,
        /// Quiet inset well for rails, segmented tracks, and filter wells.
        surface_recessed,
        /// Opaque elevated surface for popovers, menus, dialogs, and palette.
        surface_raised,
        /// Second elevation step for a popover over another raised overlay.
        surface_nested,
        /// Tucked composer drawer surface.
        surface_drawer,
        /// Recessed fill for inline chips, keycaps, and subtle badges.
        chip_fill,
        /// Quiet wash behind the user's own messages.
        mine,
        /// Translucent modal backdrop.
        scrim,
        /// Translucent resting hover wash.
        hover_wash,
        /// Translucent fill for a selected row at rest.
        selected_subtle,
        /// Translucent fill for the highlighted row.
        selected,
        /// Translucent pointer-down wash.
        pressed_wash,
        /// Translucent structural divider.
        hairline,
        /// Translucent standard control border.
        border_control,
        /// Translucent emphasized control border.
        border_strong,
        /// Translucent border for dashed empty slots.
        border_dashed,
        /// Primary body and UI copy ([`TEXT`]).
        text,
        /// Headings and active titles ([`TEXT`]).
        text_strong,
        /// Secondary labels ([`SECONDARY`]).
        text_secondary,
        /// Subtitles, names, branches, and timestamps ([`SECONDARY`]).
        muted,
        /// Hints, placeholders, resting icons, and empty copy ([`LEGIBLE`]).
        faint,
        /// Interactive accent as a fill or ring (`base0D`, [`GRAPHIC`]).
        accent,
        /// Accent as text: links and highlights (`base0D`, [`LEGIBLE`]).
        accent_text,
        /// Ink over an `accent` fill ([`LEGIBLE`]).
        on_accent,
        /// Steer mode and extra-high effort (`base09`, [`LEGIBLE`]).
        steer,
        /// Ink over a `steer` fill ([`LEGIBLE`]).
        on_steer,
        /// Information, remote environments, and `@file` chips (`base0C`).
        info,
        /// Delegated threads and `/command`s (`base0E`).
        delegated,
        /// Destructive actions, errors, and removals (`base08`).
        danger,
        /// Ink over a `danger` fill ([`LEGIBLE`]).
        on_danger,
        /// Positive statuses and additions (`base0B`).
        success,
        /// Warnings and favorites (`base0A`).
        warning,
        /// Added diff line wash.
        added,
        /// Added diff word wash.
        added_word,
        /// Removed diff line wash.
        removed,
        /// Removed diff word wash.
        removed_word,
        ;
        /// Nine distinct inks for project monograms ([`LEGIBLE`]).
        project: [C; 9],
        /// Syntax highlighting.
        syntax: Syntax<C>,
    }
}

impl Roles<Rgba> {
    /// Derives every role from `scheme`.
    #[must_use]
    #[expect(
        clippy::too_many_lines,
        reason = "one pass keeps each role next to the surfaces it is checked against"
    )]
    pub fn derive(scheme: &Scheme) -> Self {
        let base = *scheme.base();
        let dark = scheme.appearance() == Appearance::Dark;
        let toward = if dark { Toward::White } else { Toward::Black };
        let ground = |color: Rgba| toward.ground(color, TEXT);
        let (background, surface, wash) = (ground(base[0x0]), ground(base[0x1]), ground(base[0x2]));
        let (lightest, darkest) = (ground(scheme.lightest()), scheme.darkest());

        let sidebar = ground(if dark {
            if surface.luminance() > background.luminance() {
                background.shift_lightness(-0.015)
            } else {
                surface
            }
        } else if surface.luminance() > background.luminance() {
            background.over(wash, background.reach(wash, 0.024))
        } else {
            surface
        });
        let surface_recessed = ground(if dark {
            background.over(surface, 0.60)
        } else {
            background.over(wash, background.reach(wash, 0.032))
        });
        let surface_drawer = ground(background.over(surface, 0.85));
        let mine = ground(background.over(
            wash,
            background.reach(wash, if dark { 0.038 } else { 0.032 }),
        ));
        let chip_fill = ground(if dark {
            surface.over(wash, 0.35)
        } else {
            background.over(wash, background.reach(wash, 0.028))
        });
        let surface_raised = if dark {
            ground(surface.over(wash, surface.reach(wash, 0.045)))
        } else {
            lightest
        };
        let surface_nested = if dark {
            ground(surface_raised.shift_lightness(0.045))
        } else {
            lightest
        };
        let interactive = wash.mix(base[0x5], 0.35);
        let tinted = [background, surface, sidebar, surface_raised, surface_nested];
        let tint = |step: f32| {
            let opacity = background
                .reach(interactive, step)
                .max(surface.reach(interactive, step))
                .max(sidebar.reach(interactive, step));
            let grounded = |opacity: f32| {
                tinted
                    .iter()
                    .all(|under| toward.end().contrast(under.over(interactive, opacity)) >= TEXT)
            };
            interactive.alpha(if grounded(opacity) {
                opacity
            } else {
                opacity * (1.0 - bisect(|less| grounded(opacity * (1.0 - less))))
            })
        };
        let hover_wash = tint(0.030);
        let selected_subtle = tint(0.040);
        let selected = tint(0.055);
        let pressed_wash = tint(0.065);
        let scrim = darkest.alpha(if dark { 0.50 } else { 0.32 });

        let backgrounds = [
            background,
            sidebar,
            surface,
            surface_recessed,
            surface_drawer,
            chip_fill,
            mine,
            surface_raised,
            surface_nested,
            selected.flatten(background),
            selected.flatten(surface),
            selected.flatten(sidebar),
            selected.flatten(surface_raised),
            selected.flatten(surface_nested),
        ];
        let legible = |color: Rgba, min: f32| color.legible(&backgrounds, toward, min);
        let text = legible(base[0x5], TEXT);
        let strong = if base[0x6].chroma() > 0.04
            || base[0x6].contrast(background) <= text.contrast(background)
        {
            text.shift_lightness(if dark { 0.08 } else { -0.08 })
        } else {
            base[0x6]
        };
        let text_strong = legible(strong, TEXT);
        let text_secondary = legible(base[0x5].mix(base[0x4], 0.35), SECONDARY);
        let muted = legible(base[0x4], SECONDARY);
        let faint = legible(base[0x3], LEGIBLE);

        let accent = legible(base[0xD], GRAPHIC);
        let accent_text = legible(base[0xD], LEGIBLE);
        let steer = legible(base[0x9], LEGIBLE);
        let on = |fill: Rgba| {
            let best = [background, base[0x7], lightest, darkest]
                .into_iter()
                .max_by(|left, right| left.contrast(fill).total_cmp(&right.contrast(fill)))
                .unwrap_or(background);
            if best.contrast(fill) >= LEGIBLE {
                best
            } else if Rgba::WHITE.contrast(fill) >= Rgba::BLACK.contrast(fill) {
                Rgba::WHITE
            } else {
                Rgba::BLACK
            }
        };
        let danger = legible(base[0x8], LEGIBLE);
        let success = legible(base[0xB], LEGIBLE);

        let (line, word) = if dark { (0.14, 0.28) } else { (0.12, 0.24) };
        let added = ground(background.over(success, line));
        let added_word = ground(background.over(success, word));
        let removed = ground(background.over(danger, line));
        let removed_word = ground(background.over(danger, word));
        let code = |color: Rgba| {
            color.legible(
                &[background, surface, added_word, removed_word],
                toward,
                LEGIBLE,
            )
        };

        Self {
            canvas: background,
            sidebar,
            surface,
            surface_recessed,
            surface_raised,
            surface_nested,
            surface_drawer,
            chip_fill,
            mine,
            scrim,
            hover_wash,
            selected_subtle,
            selected,
            pressed_wash,
            hairline: text.alpha(if dark { 0.11 } else { 0.12 }),
            border_control: text.alpha(if dark { 0.15 } else { 0.17 }),
            border_strong: text.alpha(0.24),
            border_dashed: muted.alpha(0.45),
            text,
            text_strong,
            text_secondary,
            muted,
            faint,
            accent,
            accent_text,
            on_accent: on(accent),
            steer,
            on_steer: on(steer),
            info: legible(base[0xC], LEGIBLE),
            delegated: legible(base[0xE], LEGIBLE),
            danger,
            on_danger: on(danger),
            success,
            warning: legible(base[0xA], LEGIBLE),
            added,
            added_word,
            removed,
            removed_word,
            project: [
                base[0xD], base[0xB], base[0xE], base[0x9], base[0xC], base[0x8], base[0xA],
                base[0xF], base[0x4],
            ]
            .map(|color| legible(color, LEGIBLE)),
            syntax: Syntax {
                keyword: code(base[0xE]),
                string: code(base[0xB]),
                constant: code(base[0x9]),
                comment: code(faint),
                type_name: code(base[0xA]),
                function: code(base[0xD]),
                property: code(base[0x8]),
                punctuation: code(muted),
                inserted: code(success),
                deleted: code(danger),
                plain: code(text),
                regex: code(base[0xC]),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::{GRAPHIC, LEGIBLE, Roles, SECONDARY, Scheme, TEXT};
    use crate::theme::Rgba;

    fn scheme() -> impl Strategy<Value = Scheme> {
        proptest::array::uniform16(any::<[u8; 3]>())
            .prop_map(|base| Scheme::new(base.map(Rgba::from_srgb8)))
    }

    proptest! {
        /// Before any terminal reduces them, every foreground keeps its floor
        /// on every background it is drawn on, whatever the scheme.
        #[test]
        fn foregrounds_keep_their_contrast_floor(scheme in scheme()) {
            let roles = Roles::derive(&scheme);
            let mut grounds = vec![
                roles.canvas,
                roles.sidebar,
                roles.surface,
                roles.surface_recessed,
                roles.surface_drawer,
                roles.chip_fill,
                roles.mine,
                roles.surface_raised,
                roles.surface_nested,
            ];
            for under in [
                roles.canvas,
                roles.sidebar,
                roles.surface,
                roles.surface_raised,
                roles.surface_nested,
            ] {
                grounds.push(roles.selected.flatten(under));
            }
            let code = [roles.canvas, roles.surface, roles.added_word, roles.removed_word];
            let syntax = roles.syntax;
            let mut checks = vec![
                ("text", roles.text, TEXT, grounds.clone()),
                ("text_strong", roles.text_strong, TEXT, grounds.clone()),
                ("text_secondary", roles.text_secondary, SECONDARY, grounds.clone()),
                ("muted", roles.muted, SECONDARY, grounds.clone()),
                ("faint", roles.faint, LEGIBLE, grounds.clone()),
                ("accent", roles.accent, GRAPHIC, grounds.clone()),
                ("accent_text", roles.accent_text, LEGIBLE, grounds.clone()),
                ("steer", roles.steer, LEGIBLE, grounds.clone()),
                ("info", roles.info, LEGIBLE, grounds.clone()),
                ("delegated", roles.delegated, LEGIBLE, grounds.clone()),
                ("danger", roles.danger, LEGIBLE, grounds.clone()),
                ("success", roles.success, LEGIBLE, grounds.clone()),
                ("warning", roles.warning, LEGIBLE, grounds.clone()),
                ("on_accent", roles.on_accent, LEGIBLE, vec![roles.accent]),
                ("on_steer", roles.on_steer, LEGIBLE, vec![roles.steer]),
                ("on_danger", roles.on_danger, LEGIBLE, vec![roles.danger]),
            ];
            checks.extend(roles.project.map(|ink| ("project", ink, LEGIBLE, grounds.clone())));
            checks.extend(
                [
                    syntax.keyword,
                    syntax.string,
                    syntax.constant,
                    syntax.comment,
                    syntax.type_name,
                    syntax.function,
                    syntax.property,
                    syntax.punctuation,
                    syntax.inserted,
                    syntax.deleted,
                    syntax.plain,
                    syntax.regex,
                ]
                .map(|ink| ("syntax", ink, LEGIBLE, code.to_vec())),
            );
            for (role, ink, floor, backgrounds) in checks {
                let worst = ink.worst_contrast(&backgrounds);
                prop_assert!(worst >= floor, "{role}: {worst:.2} < {floor} in {scheme:?}");
            }
        }
    }
}
