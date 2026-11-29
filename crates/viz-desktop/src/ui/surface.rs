//! Cards, flat popovers, combobox shells, tucked drawers, scroll viewports,
//! and inline pickers.

use rune::{Align, Color, El, ScrollFade, ScrollSpec, Side, col, row, text};
use rune_kit::{Keybind, Menu, MenuItem, Placement, ScrollBar, ScrollBarStyle, scrim};

use super::rule;
use crate::{
    motion,
    theme::{
        CARD_INSET, COMPOSER_DRAWER_INSET, COMPOSER_DRAWER_OVERLAP, DIALOG_INSET, HAIRLINE,
        ICON_SMALL, RADIUS_CARD, RADIUS_CONTROL, RADIUS_XS, S2, S4, S6, S8, S10, S12, S16, S28,
        Size, Theme,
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
pub fn picker_trigger(key: impl Into<String>, open: bool, size: Size, t: &Theme) -> El {
    row()
        .key(key)
        .role("combobox")
        .expanded(open)
        .focusable(true)
        .focus_ring(HAIRLINE, -HAIRLINE, t.accent)
        .hover_group()
        .h(size.height())
        .px(if size.height() < S28 { S6 } else { S8 })
        .gap(S6)
        .center_y()
        .min_w(0.0)
        .radius(RADIUS_CONTROL)
        .hover(t.hover_wash)
        .fill(if open {
            t.hover_wash
        } else {
            rune::Color::TRANSPARENT
        })
}

/// A [`picker_trigger`]'s trailing chevron, turned while its popover is open.
pub fn picker_chevron(open: bool, t: &Theme) -> El {
    motion::chevron(&super::CHEVRON_OPEN, ICON_SMALL, open, std::f32::consts::PI)
        .key("chevron")
        .color(t.muted)
        .group_color(t.text)
        .a11y_hidden()
}

/// Flat base16 container card variants (zero blur, zero drop shadows).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Card {
    /// Elevated surface with a hairline: tool output, composer shell, panels.
    Surface,
    /// Quiet inset well: filter wells, provider rails, preview mats.
    Recessed,
}

impl Card {
    /// The surface alone, for compound cards whose children own their insets.
    pub fn frame(self, t: &Theme) -> El {
        match self {
            Self::Surface => col()
                .w_full()
                .radius(RADIUS_CARD)
                .fill(t.surface)
                .border(HAIRLINE, t.hairline),
            Self::Recessed => col()
                .w_full()
                .radius(RADIUS_CARD)
                .fill(t.surface_recessed)
                .border(HAIRLINE, t.hairline),
        }
    }

    /// The surface with [`CARD_INSET`] padding and [`S8`] vertical gap.
    pub fn build(self, t: &Theme) -> El {
        self.frame(t).padding(CARD_INSET).gap(S8)
    }
}

/// Flat overlay surface matching borderless dark-mode context menus.
///
/// Dark mode separates floating surfaces by stepping `fill` above the surface
/// underneath, so no outer border is needed. Light mode sits white-on-white
/// without shadows, so it keeps a quiet `t.hairline` edge.
fn overlay_fill_surface(el: El, radius: f32, fill: Color, t: &Theme) -> El {
    let surface = el.radius(radius).fill(fill);
    if t.k.dark {
        surface
    } else {
        surface.border(HAIRLINE, t.hairline)
    }
}

/// Flat raised overlay surface matching borderless dark-mode context menus.
pub fn overlay_surface(el: El, radius: f32, t: &Theme) -> El {
    overlay_fill_surface(el, radius, t.surface_raised, t)
}

/// Flat raised popover surface at a fixed width for app-drawn popovers,
/// pickers, and details cards.
///
/// The [`RADIUS_CONTROL`] corner is concentric with [`RADIUS_XS`] rows inset
/// by [`MENU_INSET`], so list bodies should pad by exactly that inset.
pub fn popover_frame(key: impl Into<String>, width: f32, t: &Theme) -> El {
    overlay_surface(
        col().key(key).w(width).clip_rounded(RADIUS_CONTROL),
        RADIUS_CONTROL,
        t,
    )
}

/// Flat raised popover surface for a secondary popover anchored directly over
/// another raised overlay (such as a submenu or nested access picker).
///
/// Dark mode steps up to `t.surface_nested` so the child separates from its
/// parent without an outer border; light mode relies on its `t.hairline` edge.
pub fn nested_popover_frame(key: impl Into<String>, width: f32, t: &Theme) -> El {
    overlay_fill_surface(
        col().key(key).w(width).clip_rounded(RADIUS_CONTROL),
        RADIUS_CONTROL,
        t.surface_nested,
        t,
    )
}

/// Mounts a scrolling surface at a keyed anchor. Rune flips it and fits its
/// main axis to the available room. The cross-axis bound keeps side-opening
/// panels short enough to scroll and dropdowns narrow enough to stay in view.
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

/// Reusable flat combobox / command-palette / completion shell: optional
/// header or plain search input, hairline rules, instant-update scrollable
/// list with linear fades (or a custom/virtual list viewport), empty or
/// loading fallback, optional pinned strip, and optional footer.
pub struct ComboboxShell {
    key: String,
    width: f32,
    max_height: f32,
    header: Option<El>,
    search: Option<El>,
    list_label: Option<String>,
    list: Option<El>,
    items: Vec<El>,
    empty: Option<El>,
    strip: Option<El>,
    footer: Option<El>,
    footer_padded: bool,
    nested: bool,
}

/// Starts a flat [`ComboboxShell`] whose scroll viewport is keyed `key`, so
/// reducers can pass the same constant to `Effect::ScrollIntoView`.
pub fn combobox_shell(key: impl Into<String>) -> ComboboxShell {
    ComboboxShell {
        key: key.into(),
        width: 280.0,
        max_height: 280.0,
        header: None,
        search: None,
        list_label: None,
        list: None,
        items: Vec::new(),
        empty: None,
        strip: None,
        footer: None,
        footer_padded: true,
        nested: false,
    }
}

impl ComboboxShell {
    /// Sets the shell's fixed width in points (default `280pt`).
    pub const fn width(mut self, points: f32) -> Self {
        self.width = points;
        self
    }

    /// Uses the second dark-mode elevation step when the combobox opens on top
    /// of another raised overlay surface.
    pub const fn nested(mut self, nested: bool) -> Self {
        self.nested = nested;
        self
    }

    /// Sets the scrollable list's maximum height in points (default `280pt`).
    pub const fn max_height(mut self, points: f32) -> Self {
        self.max_height = points;
        self
    }

    /// Sets a full-bleed top header bar separated by a hairline rule.
    pub fn header(mut self, header: El) -> Self {
        self.header = Some(header);
        self
    }

    /// Sets the top search input slot (typically `rune_kit::TextInput` with
    /// `.plain()`).
    pub fn search(mut self, input: El) -> Self {
        self.search = Some(input);
        self
    }

    /// Sets the accessibility label on the built-in `listbox` container.
    pub fn list_label(mut self, label: impl Into<String>) -> Self {
        self.list_label = Some(label.into());
        self
    }

    /// Supplies a custom scroll list viewport (for example virtual rows),
    /// bypassing the built-in list wrapper when non-empty.
    pub fn list(mut self, viewport: El) -> Self {
        self.list = Some(viewport);
        self
    }

    /// Populates the scrollable option rows.
    pub fn items(mut self, items: impl IntoIterator<Item = El>) -> Self {
        self.items = items.into_iter().collect();
        self
    }

    /// Fallback content shown when `items` and `list` are both empty.
    pub fn empty(mut self, fallback: El) -> Self {
        self.empty = Some(fallback);
        self
    }

    /// Optional pinned strip rendered below the list and above the footer,
    /// separated by hairline rules.
    pub fn strip(mut self, strip: El) -> Self {
        self.strip = Some(strip);
        self
    }

    /// Optional sticky footer separated by a hairline and padded by `8×6pt`
    /// (e.g., toggles or action buttons).
    pub fn footer(mut self, footer: El) -> Self {
        self.footer = Some(footer);
        self.footer_padded = true;
        self
    }

    /// Optional full-bleed sticky footer separated by a hairline (e.g.,
    /// [`hint_bar`]).
    pub fn footer_raw(mut self, footer: El) -> Self {
        self.footer = Some(footer);
        self.footer_padded = false;
        self
    }

    /// Builds the flat combobox shell against `t`.
    pub fn build(self, t: &Theme) -> El {
        let mut shell = col()
            .key(format!("{}-shell", self.key))
            .clip_rounded(RADIUS_CONTROL)
            .w(self.width);

        if let Some(header) = self.header {
            shell = shell.child(header).child(rule(t));
        }

        if let Some(search) = self.search {
            shell = shell
                .child(row().w_full().px(S6).py(S4).child(search))
                .child(rule(t));
        }

        if let Some(list) = self.list {
            shell = shell.child(list);
        } else if self.items.is_empty() {
            if let Some(empty) = self.empty {
                shell = shell.child(row().w_full().padding(S12).center().child(empty));
            }
        } else {
            let mut list = col()
                .key(format!("{}-list", self.key))
                .role("listbox")
                .w_full()
                .padding(MENU_INSET)
                .gap(S2)
                .instant_changes()
                .children(self.items);
            if let Some(label) = self.list_label {
                list = list.label(label);
            }
            let viewport = col()
                .key(&self.key)
                .w_full()
                .max_h(self.max_height)
                .scroll(ScrollSpec {
                    stick_bottom: false,
                })
                .scroll_fade(ScrollFade::strength(S16).linear())
                .scroll_margin(S8)
                .child(list)
                .scroll_bar_styled(ScrollBarStyle::scroll_view(&t.overlay));
            shell = shell.child(viewport);
        }

        if let Some(strip) = self.strip {
            shell = shell.child(rule(t)).child(strip);
        }

        if let Some(footer) = self.footer {
            shell = shell.child(rule(t)).child(if self.footer_padded {
                row().w_full().px(S8).py(S6).child(footer)
            } else {
                footer
            });
        }
        let fill = if self.nested {
            t.surface_nested
        } else {
            t.surface_raised
        };
        overlay_fill_surface(shell, RADIUS_CONTROL, fill, t)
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
        t: &Theme,
        layer: &mut Vec<El>,
    ) {
        let scrim_key = format!("{}-scrim", self.key);
        let dialog = self
            .build(t)
            .role("dialog")
            .label(a11y_label)
            .focus_return(anchor)
            .modal(true, close);
        layer.push(scrim(scrim_key, close));
        layer.push(rune_kit::popover::anchored(
            &t.overlay, dialog, anchor, placement, gap,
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
    t: &Theme,
) -> El {
    let mut bar = row()
        .w_full()
        .px(if compact { S10 } else { DIALOG_INSET })
        .gap(if compact { S10 } else { S16 })
        .center_y();
    bar = if compact {
        bar.py(S6).fill(t.surface_recessed)
    } else {
        bar.h(Size::Large.height())
    };
    let font = if compact { t.micro } else { t.small };
    for (keys, name) in hints {
        bar = bar.child(hint_pair(keys, name, font, t));
    }
    if let Some((keys, name)) = trailing {
        bar = bar
            .child(rune::spacer())
            .child(hint_pair(keys, name, font, t));
    }
    bar
}

fn hint_pair(keys: &[&str], name: &str, font: rune::TextStyle, t: &Theme) -> El {
    let mut item = row().gap(S4).center_y();
    if !keys.is_empty() {
        item = item.child(Keybind::new(keys).build(&t.overlay));
    }
    item.child(text(name).font(font).color(t.faint))
}

/// Flat drawer tucked cleanly behind the composer's top border (`@`/`$`/`/`
/// completion menus, approvals, questions, queued prompts).
pub fn tucked_drawer(key: impl Into<String>, order: i16, body: El, t: &Theme) -> El {
    col()
        .key(key)
        .paint_order(order)
        .mx(COMPOSER_DRAWER_INSET)
        .mb(-COMPOSER_DRAWER_OVERLAP)
        .pb(COMPOSER_DRAWER_OVERLAP)
        .corners([RADIUS_CARD, RADIUS_CARD, 0.0, 0.0])
        .fill(t.surface_drawer)
        .border(HAIRLINE, t.hairline)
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
pub fn scroll_viewport(key: impl Into<String>, mode: ScrollMode, content: El, t: &Theme) -> El {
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
        .scroll_bar_styled(ScrollBarStyle::scroll_view(&t.k))
}

/// Mounts a full-screen flat image lightbox backed by `rune_kit::Preview` with
/// scrim, zoom/pan controls, and optional floating overlay children.
#[expect(
    clippy::too_many_arguments,
    reason = "shared lightbox helper bridges image state, close handler, optional overlay, and theme"
)]
pub fn image_lightbox(
    scrim_key: &'static str,
    window: [f32; 2],
    natural: [f32; 2],
    picture: El,
    zoom: &rune_kit::ImageZoom,
    on_close: fn(&mut crate::app::Desktop, &mut rune::Tx),
    overlay: Option<El>,
    reduced: bool,
    t: &Theme,
    layer: &mut Vec<El>,
) {
    layer.push(
        rune::el()
            .key(scrim_key)
            .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
            .fill(t.scrim)
            .transition(motion::scrim()),
    );
    let viewer = rune_kit::Preview::new(
        |s: &mut crate::app::Desktop| &mut s.widgets.image_zoom,
        natural,
        picture,
    )
    .icons(&super::MINUS, &super::PLUS)
    .on_close(on_close)
    .build(zoom, &t.overlay, window, reduced);
    layer.push(viewer.children(overlay));
}

/// Appends an iterator of [`MenuItem`]s onto `menu`.
pub fn menu_items(menu: Menu, items: impl IntoIterator<Item = MenuItem>) -> Menu {
    items.into_iter().fold(menu, Menu::item)
}
