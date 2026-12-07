//! Cards, flat popovers, combobox shells, tucked drawers, scroll viewports,
//! and inline pickers.

use rune::{Align, Color, El, ScrollFade, ScrollSpec, Side, col, row, text};
use rune_kit::{Keybind, Menu, MenuItem, Placement, ScrollBar, ScrollBarStyle, scrim};

use super::rule;
use crate::{
    motion,
    theme::{
        COMPOSER_DRAWER_INSET, COMPOSER_DRAWER_OVERLAP, DIALOG_INSET, HAIRLINE, ICON_SMALL,
        RADIUS_CARD, RADIUS_CONTROL, RADIUS_XS, S4, S6, S8, S10, S12, S16, S28, Size, Theme,
    },
};

/// The model picker's trigger max width.
pub const MODEL_TRIGGER_MAX: f32 = 240.0;
/// Padding between a [`popover_frame`] edge and its [`RADIUS_XS`] rows.
pub const MENU_INSET: f32 = RADIUS_CONTROL - RADIUS_XS;
/// A menu's narrowest width.
pub const MENU_WIDTH: f32 = 196.0;

/// The shell every picker trigger shares: a ghost combobox row of `size` height
/// that washes while hovered or open. Callers add the glyph, label, and
/// [`picker_chevron`].
pub fn picker_trigger(key: impl Into<String>, open: bool, size: Size, theme: &Theme) -> El {
    row()
        .key(key)
        .role("combobox")
        .expanded(open)
        .focusable(true)
        .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
        .hover_group()
        .h(size.height())
        .px(if size.height() < S28 { S6 } else { S8 })
        .gap(S6)
        .center_y()
        .min_w(0.0)
        .radius(RADIUS_CONTROL)
        .hover(theme.hover_wash)
        .fill(if open {
            theme.hover_wash
        } else {
            Color::TRANSPARENT
        })
}

/// A [`picker_trigger`]'s trailing chevron, turned while its popover is open.
#[must_use]
pub fn picker_chevron(open: bool, theme: &Theme) -> El {
    motion::chevron(&super::CHEVRON_OPEN, ICON_SMALL, open, std::f32::consts::PI)
        .key("chevron")
        .color(theme.muted)
        .group_color(theme.text)
        .a11y_hidden()
}

/// Flat base16 container card variants (zero blur, zero drop shadows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Card {
    /// Elevated surface with a hairline: tool output, composer shell, panels.
    Surface,
}

impl Card {
    /// The surface alone, for compound cards whose children own their insets.
    #[must_use]
    pub fn frame(self, theme: &Theme) -> El {
        match self {
            Self::Surface => col()
                .w_full()
                .radius(RADIUS_CARD)
                .fill(theme.surface)
                .border(HAIRLINE, theme.hairline),
        }
    }
}

/// Flat overlay surface matching borderless dark-mode context menus.
///
/// Dark mode separates floating surfaces by stepping `fill` above the surface
/// underneath, so no outer border is needed. Light mode sits white-on-white
/// without shadows, so it keeps a quiet `theme.hairline` edge.
fn overlay_fill_surface(el: El, radius: f32, fill: Color, theme: &Theme) -> El {
    let surface = el.radius(radius).fill(fill);
    if theme.k.dark {
        surface
    } else {
        surface.border(HAIRLINE, theme.hairline)
    }
}

/// Flat raised overlay surface matching borderless dark-mode context menus.
#[must_use]
pub fn overlay_surface(el: El, radius: f32, theme: &Theme) -> El {
    overlay_fill_surface(el, radius, theme.surface_raised, theme)
}

/// Flat raised popover surface at a fixed width for app-drawn popovers,
/// pickers, and details cards.
///
/// The [`RADIUS_CONTROL`] corner is concentric with [`RADIUS_XS`] rows inset
/// by [`MENU_INSET`], so list bodies should pad by exactly that inset.
pub fn popover_frame(key: impl Into<String>, width: f32, theme: &Theme) -> El {
    overlay_surface(
        col().key(key).w(width).clip_rounded(RADIUS_CONTROL),
        RADIUS_CONTROL,
        theme,
    )
}

/// Flat raised popover surface for a secondary popover anchored directly over
/// another raised overlay (such as a submenu or nested access picker).
///
/// Dark mode steps up to `theme.surface_nested` so the child separates from its
/// parent without an outer border; light mode relies on its `theme.hairline`
/// edge.
pub fn nested_popover_frame(key: impl Into<String>, width: f32, theme: &Theme) -> El {
    overlay_fill_surface(
        col().key(key).w(width).clip_rounded(RADIUS_CONTROL),
        RADIUS_CONTROL,
        theme.surface_nested,
        theme,
    )
}

/// Mounts a scrolling surface at a keyed anchor.
///
/// Rune flips it and fits its
/// main axis to the available room. The cross-axis bound keeps side-opening
/// panels short enough to scroll and dropdowns narrow enough to stay in view.
#[must_use]
#[expect(
    clippy::too_many_arguments,
    reason = "public anchoring helper signature is shared with viz-desktop; frame, anchor, placement, gap, bounds, and content are independent"
)]
pub fn anchored_popover(
    frame: El,
    anchor_key: &str,
    (side, align): (Side, Align),
    gap: f32,
    [width, height]: [f32; 2],
    content: El,
) -> El {
    frame
        .min_w(0.0)
        .min_h(0.0)
        .max_w((width - S16).max(0.0))
        .max_h((height - S16).max(0.0))
        .child(rune_kit::popover::fit_scroll(content))
        .anchored_fit(anchor_key, side, align, gap)
        .instant_changes()
        .motion_intent(rune::MotionIntent::CUT)
}

/// Reusable flat combobox / completion shell.
///
/// It has an optional header or plain search
/// input, hairline rules, a list (usually [`super::option_list`]) or an empty
/// or loading fallback, optional pinned strip, and optional footer.
#[expect(
    missing_debug_implementations,
    reason = "holds Rune elements and hooks, which are not Debug"
)]
pub struct ComboboxShell {
    key: String,
    width: f32,
    header: Option<El>,
    search: Option<El>,
    list: Option<El>,
    empty: Option<El>,
    strip: Option<El>,
    footer: Option<El>,
    footer_padded: bool,
}

/// Starts a flat [`ComboboxShell`] keyed `key`.
pub fn combobox_shell(key: impl Into<String>) -> ComboboxShell {
    ComboboxShell {
        key: key.into(),
        width: 280.0,
        header: None,
        search: None,
        list: None,
        empty: None,
        strip: None,
        footer: None,
        footer_padded: true,
    }
}

impl ComboboxShell {
    /// Sets the shell's fixed width in points (default `280pt`).
    #[must_use]
    pub const fn width(mut self, points: f32) -> Self {
        self.width = points;
        self
    }

    /// Sets a full-bleed top header bar separated by a hairline rule.
    #[must_use]
    pub fn header(mut self, header: El) -> Self {
        self.header = Some(header);
        self
    }

    /// Sets the top search input slot (typically `rune_kit::TextInput` with
    /// `.plain()`).
    #[must_use]
    pub fn search(mut self, input: El) -> Self {
        self.search = Some(input);
        self
    }

    /// Sets the scrollable list, shown instead of [`Self::empty`].
    #[must_use]
    pub fn list(mut self, viewport: El) -> Self {
        self.list = Some(viewport);
        self
    }

    /// Fallback content shown when `items` and `list` are both empty.
    #[must_use]
    pub fn empty(mut self, fallback: El) -> Self {
        self.empty = Some(fallback);
        self
    }

    /// Optional pinned strip rendered below the list and above the footer,
    /// separated by hairline rules.
    #[must_use]
    pub fn strip(mut self, strip: El) -> Self {
        self.strip = Some(strip);
        self
    }

    /// Optional sticky footer separated by a hairline and padded by `8×6pt`
    /// (e.g., toggles or action buttons).
    #[must_use]
    pub fn footer(mut self, footer: El) -> Self {
        self.footer = Some(footer);
        self.footer_padded = true;
        self
    }

    /// Optional full-bleed sticky footer separated by a hairline (e.g.,
    /// [`hint_bar`]).
    #[must_use]
    pub fn footer_raw(mut self, footer: El) -> Self {
        self.footer = Some(footer);
        self.footer_padded = false;
        self
    }

    /// Builds the flat combobox shell against `theme`.
    #[must_use]
    pub fn build(self, theme: &Theme) -> El {
        let mut shell = col()
            .key(format!("{}-shell", self.key))
            .clip_rounded(RADIUS_CONTROL)
            .w(self.width);

        if let Some(header) = self.header {
            shell = shell.child(header).child(rule(theme));
        }

        if let Some(search) = self.search {
            shell = shell
                .child(row().w_full().px(S6).py(S4).child(search))
                .child(rule(theme));
        }

        if let Some(list) = self.list {
            shell = shell.child(list);
        } else if let Some(empty) = self.empty {
            shell = shell.child(row().w_full().padding(S12).center().child(empty));
        }

        if let Some(strip) = self.strip {
            shell = shell.child(rule(theme)).child(strip);
        }

        if let Some(footer) = self.footer {
            shell = shell.child(rule(theme)).child(if self.footer_padded {
                row().w_full().px(S8).py(S6).child(footer)
            } else {
                footer
            });
        }
        overlay_fill_surface(shell, RADIUS_CONTROL, theme.surface_raised, theme)
    }

    /// Builds the combobox shell as a modal anchored dialog with a
    /// click-outside scrim, focus return to `anchor`, and `Escape` dismissal.
    #[expect(
        clippy::too_many_arguments,
        reason = "combines anchor placement, accessible label, dismiss handler, theme, and overlay layer"
    )]
    pub fn mount<S: 'static>(
        self,
        anchor: &str,
        placement: Placement,
        gap: f32,
        a11y_label: &str,
        close: fn(&mut S),
        theme: &Theme,
        layer: &mut Vec<El>,
    ) {
        let scrim_key = format!("{}-scrim", self.key);
        let dialog = self
            .build(theme)
            .role("dialog")
            .label(a11y_label)
            .focus_return(anchor)
            .modal(true, close);
        layer.push(scrim(scrim_key, close));
        layer.push(rune_kit::popover::anchored(
            &theme.overlay,
            dialog,
            anchor,
            placement,
            gap,
        ));
    }
}

/// Keyboard shortcut hint footer bar using `rune_kit::Keybind`.
///
/// Renders `hints` left-aligned; when `trailing` is `Some`, pushes that hint
/// to the trailing edge with a flexible spacer.
pub fn hint_bar<'a>(
    hints: impl IntoIterator<Item = (&'a [&'a str], &'a str)>,
    trailing: Option<(&'a [&'a str], &'a str)>,
    compact: bool,
    theme: &Theme,
) -> El {
    let mut bar = row()
        .w_full()
        .px(if compact { S10 } else { DIALOG_INSET })
        .gap(if compact { S10 } else { S16 })
        .center_y();
    bar = if compact {
        bar.py(S6).fill(theme.surface_recessed)
    } else {
        bar.h(Size::Large.height())
    };
    let font = if compact { theme.micro } else { theme.small };
    for (keys, name) in hints {
        bar = bar.child(hint_pair(keys, name, font, theme));
    }
    if let Some((keys, name)) = trailing {
        bar = bar
            .child(rune::spacer())
            .child(hint_pair(keys, name, font, theme));
    }
    bar
}

fn hint_pair(keys: &[&str], name: &str, font: rune::TextStyle, theme: &Theme) -> El {
    let mut item = row().gap(S4).center_y();
    if !keys.is_empty() {
        item = item.child(Keybind::new(keys).build(&theme.overlay));
    }
    item.child(text(name).font(font).color(theme.faint))
}

/// Flat drawer tucked cleanly behind the composer's top border (`@`/`$`/`/`
/// completion menus, approvals, questions).
pub fn tucked_drawer(key: impl Into<String>, order: i16, body: El, theme: &Theme) -> El {
    col()
        .key(key)
        .paint_order(order)
        .mx(COMPOSER_DRAWER_INSET)
        .mb(-COMPOSER_DRAWER_OVERLAP)
        .pb(COMPOSER_DRAWER_OVERLAP)
        .corners([RADIUS_CARD, RADIUS_CARD, 0.0, 0.0])
        .fill(theme.surface_drawer)
        .border(HAIRLINE, theme.hairline)
        .transition(motion::tucked_menu())
        .child(body)
}

/// Vertical scroll behavior for [`scroll_viewport`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ScrollMode {
    /// Standard top-anchored list or document scroll with overflow anchoring.
    #[default]
    Top,
    /// Chat/transcript scroll that stays pinned to the bottom while streaming.
    StickBottom,
}

/// Standard scroll viewport with linear `16pt` scroll edge fades, scroll
/// anchoring, `12pt` reveal margin, and themed overlay scrollbar.
pub fn scroll_viewport(key: impl Into<String>, mode: ScrollMode, content: El, theme: &Theme) -> El {
    col()
        .key(key)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec {
            stick_bottom: mode == ScrollMode::StickBottom,
        })
        .scroll_anchor()
        .scroll_fade(ScrollFade::strength(S16).linear())
        .scroll_margin(S12)
        .child(content)
        .scroll_bar_styled(ScrollBarStyle::scroll_view(&theme.k))
}

/// Mounts a full-screen flat image lightbox backed by `rune_kit::Preview` with
/// scrim, zoom/pan controls, and optional floating overlay children.
#[expect(
    clippy::too_many_arguments,
    reason = "shared lightbox helper bridges image state, its lens, close handler, optional overlay, and theme"
)]
pub fn image_lightbox<S: 'static>(
    scrim_key: &'static str,
    window: [f32; 2],
    natural: [f32; 2],
    picture: El,
    zoom: &rune_kit::ImageZoom,
    lens: fn(&mut S) -> &mut rune_kit::ImageZoom,
    on_close: fn(&mut S, &mut rune::Tx),
    overlay: Option<El>,
    reduced: bool,
    theme: &Theme,
    layer: &mut Vec<El>,
) {
    layer.push(
        rune::el()
            .key(scrim_key)
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(theme.scrim)
            .transition(motion::scrim()),
    );
    let viewer = rune_kit::Preview::new(lens, natural, picture)
        .icons(&super::MINUS, &super::PLUS)
        .on_close(on_close)
        .build(zoom, &theme.overlay, window, reduced);
    layer.push(viewer.children(overlay));
}

/// Appends an iterator of [`MenuItem`]s onto `menu`.
pub fn menu_items(menu: Menu, items: impl IntoIterator<Item = MenuItem>) -> Menu {
    items.into_iter().fold(menu, Menu::item)
}
