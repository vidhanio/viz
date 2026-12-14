//! Cards, flat popovers, combobox shells, tucked drawers, scroll viewports,
//! and inline pickers.

use rune::{Color, El, ScrollFade, ScrollSpec, Tx, col, row, text};
use rune_kit_core::{Keybind, Menu, MenuItem, Placement, ScrollBar, ScrollBarStyle, scrim};

use super::rule;
use crate::{
    app::Desktop,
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
pub fn picker_trigger(key: impl rune::IntoMemoKey, open: bool, size: Size, theme: &Theme) -> El {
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

/// Flat overlay surface matching borderless dark-mode context menus.
///
/// Dark mode separates floating surfaces by stepping `fill` above the surface
/// underneath, so no outer border is needed. Light mode sits white-on-white
/// without shadows, so it keeps a quiet `theme.hairline` edge.
fn overlay_fill_surface(el: El, radius: f32, fill: Color, theme: &Theme) -> El {
    let surface = el.radius(radius).fill(fill);
    if theme.kit.dark {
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
pub fn popover_frame(key: impl rune::IntoMemoKey, width: f32, theme: &Theme) -> El {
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
pub fn nested_popover_frame(key: impl rune::IntoMemoKey, width: f32, theme: &Theme) -> El {
    overlay_fill_surface(
        col().key(key).w(width).clip_rounded(RADIUS_CONTROL),
        RADIUS_CONTROL,
        theme.surface_nested,
        theme,
    )
}

/// Reusable flat combobox / completion shell.
///
/// It has an optional header or plain search
/// input, hairline rules, a list (usually [`super::option_list`]) or an empty
/// or loading fallback, optional pinned strip, and optional footer.
pub struct ComboboxShell {
    key: String,
    label: String,
    width: f32,
    header: Option<El>,
    search: Option<El>,
    list: Option<El>,
    empty: Option<El>,
    strip: Option<El>,
    footer: Option<ShellFooter>,
}

/// A [`ComboboxShell`]'s sticky footer below a hairline rule.
enum ShellFooter {
    /// Padded by `8×6pt` (toggles or action buttons).
    Padded(El),
    /// Full-bleed (a [`hint_bar`]).
    FullBleed(El),
}

/// Where a mounted [`ComboboxShell`] anchors: the trigger element keyed `key`,
/// the side it opens toward, and the gap between them.
pub struct ShellAnchor<'a> {
    pub key: &'a str,
    pub placement: Placement,
    pub gap: f32,
}

/// Starts a flat [`ComboboxShell`] keyed `key`.
pub fn combobox_shell(key: impl Into<String>) -> ComboboxShell {
    ComboboxShell {
        key: key.into(),
        label: String::new(),
        width: 280.0,
        header: None,
        search: None,
        list: None,
        empty: None,
        strip: None,
        footer: None,
    }
}

impl ComboboxShell {
    /// Sets the accessible label of the mounted dialog.
    #[must_use]
    pub fn label(mut self, label: impl Into<String>) -> Self {
        self.label = label.into();
        self
    }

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

    /// Sets the top search input slot (typically `rune_kit_core::TextInput`
    /// with `.plain()`).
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
        self.footer = Some(ShellFooter::Padded(footer));
        self
    }

    /// Optional full-bleed sticky footer separated by a hairline (e.g.,
    /// [`hint_bar`]).
    #[must_use]
    pub fn footer_full_bleed(mut self, footer: El) -> Self {
        self.footer = Some(ShellFooter::FullBleed(footer));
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
            shell = shell.child(rule(theme)).child(match footer {
                ShellFooter::Padded(footer) => row().w_full().px(S8).py(S6).child(footer),
                ShellFooter::FullBleed(footer) => footer,
            });
        }
        overlay_fill_surface(shell, RADIUS_CONTROL, theme.surface_raised, theme)
    }

    /// Builds the combobox shell as a modal dialog at `anchor` with a
    /// click-outside scrim, focus return to the anchor, and `Escape`
    /// dismissal through `close`.
    pub fn mount(
        self,
        anchor: &ShellAnchor<'_>,
        close: fn(&mut Desktop),
        theme: &Theme,
        layer: &mut Vec<El>,
    ) {
        let scrim_key = format!("{}-scrim", self.key);
        let label = self.label.clone();
        let dialog = self
            .build(theme)
            .role("dialog")
            .label(label)
            .focus_return(anchor.key)
            .modal(true, close);
        layer.push(scrim(scrim_key, close));
        layer.push(rune_kit_core::popover::anchored(
            &theme.overlay,
            dialog,
            anchor.key,
            anchor.placement,
            anchor.gap,
        ));
    }
}

/// Keyboard shortcut hint footer bar using `rune_kit_core::Keybind`.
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
pub fn tucked_drawer(key: impl rune::IntoMemoKey, order: i16, body: El, theme: &Theme) -> El {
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
pub fn scroll_viewport(
    key: impl rune::IntoMemoKey,
    mode: ScrollMode,
    content: El,
    theme: &Theme,
) -> El {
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
        .scroll_bar_styled(ScrollBarStyle::scroll_view(&theme.kit))
}

/// A full-screen flat image lightbox backed by `rune_kit_core::Preview`, zoomed
/// through [`crate::app::ShellWidgets::image_zoom`].
pub struct Lightbox {
    pub scrim_key: &'static str,
    /// The window size in points.
    pub window: [f32; 2],
    /// The image's natural size in points (see [`natural_size`]).
    pub natural: [f32; 2],
    pub picture: El,
    /// Floating controls drawn over the image.
    pub overlay: Option<El>,
    pub on_close: fn(&mut Desktop, &mut Tx),
    pub reduced_motion: bool,
}

impl Lightbox {
    /// Mounts the scrim and the zoomable viewer into `layer`.
    pub fn mount(self, desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) {
        layer.push(
            rune::el()
                .key(self.scrim_key)
                .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
                .fill(theme.scrim)
                .transition(motion::scrim()),
        );
        let viewer = rune_kit_core::Preview::new(
            |desktop: &mut Desktop| &mut desktop.widgets.image_zoom,
            self.natural,
            self.picture,
        )
        .icons(&super::MINUS, &super::PLUS)
        .on_close(self.on_close)
        .build(
            &desktop.widgets.image_zoom,
            &theme.overlay,
            self.window,
            self.reduced_motion,
        );
        layer.push(viewer.children(self.overlay));
    }
}

/// A decoded image's natural size in points, or a `320×240` placeholder while
/// its size is unknown.
#[expect(
    clippy::cast_precision_loss,
    reason = "decoded image dimensions fit exactly in f32"
)]
pub fn natural_size(size: Option<[u32; 2]>) -> [f32; 2] {
    size.map_or([320.0, 240.0], |[width, height]| {
        [width as f32, height as f32]
    })
}

/// Appends an iterator of [`MenuItem`]s onto `menu`.
pub fn menu_items(menu: Menu, items: impl IntoIterator<Item = MenuItem>) -> Menu {
    items.into_iter().fold(menu, Menu::item)
}
