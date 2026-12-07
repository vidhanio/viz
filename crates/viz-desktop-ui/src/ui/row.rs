//! Interactive list rows for menus, comboboxes, command palette, and details
//! cards.

use rune::{Color, El, Icon, Tx, col, icon, row, text};

use super::{CHECK, section};
use crate::theme::{HAIRLINE, ICON, ICON_SMALL, RADIUS_XS, S2, S8, S24, Theme};

type ElHook = Box<dyn FnOnce(El) -> El>;

/// Vertical row density for [`ListRow`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum RowDensity {
    /// Dense single-line row (`28pt` — sidebar filters, compact menus, branch
    /// pickers).
    Compact,
    /// Standard single-line row (`32pt` — model rows, comboboxes, command
    /// palette).
    #[default]
    Default,
    /// Two-line row (`44pt` — title + quiet subtitle).
    Tall,
}

impl RowDensity {
    const fn height(self) -> f32 {
        match self {
            Self::Compact => 28.0,
            Self::Default => 32.0,
            Self::Tall => 44.0,
        }
    }
}

/// How prominently a row is marked as chosen or keyboard-highlighted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Emphasis {
    #[default]
    Rest,
    Selected,
    Highlighted,
    Both,
}

impl Emphasis {
    const fn is_selected(self) -> bool {
        matches!(self, Self::Selected | Self::Both)
    }

    const fn is_highlighted(self) -> bool {
        matches!(self, Self::Highlighted | Self::Both)
    }

    const fn is_active(self) -> bool {
        !matches!(self, Self::Rest)
    }

    const fn with_selected(self) -> Self {
        if self.is_highlighted() {
            Self::Both
        } else {
            Self::Selected
        }
    }

    const fn without_selected(self) -> Self {
        if self.is_highlighted() {
            Self::Highlighted
        } else {
            Self::Rest
        }
    }

    const fn with_highlighted(self) -> Self {
        if self.is_selected() {
            Self::Both
        } else {
            Self::Highlighted
        }
    }

    const fn without_highlighted(self) -> Self {
        if self.is_selected() {
            Self::Selected
        } else {
            Self::Rest
        }
    }
}

/// Interactive list item for menus, comboboxes, command palette, and sidebar
/// lists.
///
/// Always truncates long titles and subtitles with `.help_when_truncated(...)`
/// so trailing badges, shortcuts, or actions never clip or overflow. Supports
/// `focus_ring_for(input_key)` so keyboard-highlighted combobox rows show their
/// focus ring while focus stays in the search input.
#[expect(
    missing_debug_implementations,
    reason = "holds Rune elements and hooks, which are not Debug"
)]
pub struct ListRow {
    key: String,
    title: String,
    subtitle: Option<String>,
    subtitle_el: Option<El>,
    density: RowDensity,
    leading: Option<El>,
    leading_icon: Option<&'static Icon>,
    trailing: Option<El>,
    detail: Option<String>,
    emphasis: Emphasis,
    disabled: bool,
    focus_for: Option<String>,
    press: Option<ElHook>,
}

/// Starts a [`ListRow`] keyed by `key` with primary `title`.
pub fn list_row(key: impl Into<String>, title: impl Into<String>) -> ListRow {
    ListRow {
        key: key.into(),
        title: title.into(),
        subtitle: None,
        subtitle_el: None,
        density: RowDensity::Default,
        leading: None,
        leading_icon: None,
        trailing: None,
        detail: None,
        emphasis: Emphasis::Rest,
        disabled: false,
        focus_for: None,
        press: None,
    }
}

/// Standard `24pt` section header row for grouped listboxes and pickers.
pub fn list_header(key: impl Into<String>, label: &str, theme: &Theme) -> El {
    row()
        .key(key)
        .w_full()
        .h(S24)
        .px(S8)
        .center_y()
        .child(section(label, theme))
}

impl ListRow {
    /// Adds a quiet truncated second line and switches density to
    /// [`RowDensity::Tall`] unless overridden.
    pub fn subtitle(mut self, subtitle: impl Into<String>) -> Self {
        self.subtitle = Some(subtitle.into());
        if self.density == RowDensity::Default {
            self.density = RowDensity::Tall;
        }
        self
    }

    /// Adds a custom second-line element (e.g. a rich search snippet) and
    /// switches density to [`RowDensity::Tall`] unless overridden.
    pub fn subtitle_el(mut self, subtitle: El) -> Self {
        self.subtitle_el = Some(subtitle);
        if self.density == RowDensity::Default {
            self.density = RowDensity::Tall;
        }
        self
    }

    /// Sets [`RowDensity`] (`Compact`, `Default`, or `Tall`).
    pub const fn density(mut self, density: RowDensity) -> Self {
        self.density = density;
        self
    }

    /// Places a custom leading element (such as a project monogram or harness
    /// mark).
    pub fn leading(mut self, el: El) -> Self {
        self.leading = Some(el);
        self
    }

    /// Places a leading Lucide icon that automatically shifts ink on hover and
    /// selection.
    pub const fn leading_icon(mut self, glyph: &'static Icon) -> Self {
        self.leading_icon = Some(glyph);
        self
    }

    /// Places a trailing element (badge, keycap group, or action button).
    pub fn trailing(mut self, el: El) -> Self {
        self.trailing = Some(el);
        self
    }

    /// Places quiet right-aligned metadata text (`theme.mono_micro`,
    /// `theme.faint`).
    pub fn detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }

    /// Marks the row as the chosen/current item: `theme.selected_subtle` fill,
    /// strong ink, and the standard trailing check mark.
    pub const fn selected(mut self, selected: bool) -> Self {
        self.emphasis = if selected {
            self.emphasis.with_selected()
        } else {
            self.emphasis.without_selected()
        };
        self
    }

    /// Marks the row as keyboard-highlighted (`theme.selected` fill, e.g.,
    /// active descendant in a combobox or palette).
    pub const fn highlighted(mut self, highlighted: bool) -> Self {
        self.emphasis = if highlighted {
            self.emphasis.with_highlighted()
        } else {
            self.emphasis.without_highlighted()
        };
        self
    }

    /// Draws the keyboard focus ring on this row whenever the input keyed
    /// `input_key` holds keyboard focus (`El::focus_ring_for`).
    pub fn focus_ring_for(mut self, input_key: impl Into<String>) -> Self {
        self.focus_for = Some(input_key.into());
        self
    }

    /// Disables activation and dims the row.
    pub const fn disabled(mut self, disabled: bool) -> Self {
        self.disabled = disabled;
        self
    }

    /// Registers a transaction-aware click/activation callback.
    pub fn on_press_tx<S: 'static>(mut self, f: impl Fn(&mut S, &mut Tx) + 'static) -> Self {
        self.press = Some(Box::new(move |el| el.on_press_tx(f)));
        self
    }

    /// Title and optional subtitle column, taking any custom subtitle element.
    fn labels(&mut self, theme: &Theme) -> El {
        let active = self.emphasis.is_active();
        let title_color = if self.disabled {
            theme.faint
        } else if active {
            theme.text_strong
        } else {
            theme.text
        };
        let mut title = text(&self.title)
            .font(if self.density == RowDensity::Compact {
                theme.panel_row
            } else if active {
                theme.ui_medium
            } else {
                theme.ui
            })
            .color(title_color)
            .truncate()
            .help_when_truncated(&self.title);
        if !self.disabled {
            title = title.group_color(theme.text_strong);
        }

        let labels = col()
            .min_w(0.0)
            .shrink()
            .grow(1.0)
            .gap(S2)
            .a11y_hidden()
            .child(title);
        if let Some(subtitle) = &self.subtitle {
            labels.child(
                text(subtitle)
                    .font(theme.small)
                    .color(theme.muted)
                    .truncate()
                    .help_when_truncated(subtitle),
            )
        } else {
            labels.children(self.subtitle_el.take())
        }
    }

    /// The row frame, hover wash, and focus stop shared by every state.
    fn frame(&self, theme: &Theme) -> El {
        let fill = if self.emphasis.is_highlighted() {
            theme.selected
        } else if self.emphasis.is_selected() {
            theme.selected_subtle
        } else {
            Color::TRANSPARENT
        };
        let mut item = row()
            .key(&self.key)
            .role("option")
            .label(&self.title)
            .focus_selected(self.emphasis.is_selected())
            .w_full()
            .h(self.density.height())
            .px(S8)
            .gap(S8)
            .center_y()
            .radius(RADIUS_XS)
            .fill(fill)
            .disabled(self.disabled);

        if let Some(subtitle) = &self.subtitle {
            item = item.description(subtitle);
        }
        if self.disabled || self.press.is_none() {
            return item;
        }
        item = item.hover_group();
        if !self.emphasis.is_highlighted() {
            item = item.hover(theme.hover_wash).press(theme.pressed_wash);
        }
        if let Some(input_key) = self.focus_for.as_deref() {
            item = item.focusable(false).preserve_focus_on_press(true);
            if self.emphasis.is_highlighted() {
                item = item.focus_ring_for(input_key, HAIRLINE, -HAIRLINE, theme.accent);
            }
        } else {
            item = item
                .focusable(true)
                .focus_ring(HAIRLINE, -HAIRLINE, theme.accent);
        }
        item
    }

    /// Appends the leading mark, detail, check, and trailing slot, then applies
    /// disabled opacity or the press handler.
    fn decorate(mut self, mut item: El, theme: &Theme) -> El {
        let icon_color = if self.emphasis.is_active() {
            theme.text
        } else {
            theme.icon_muted
        };
        let leading = self.leading.take().or_else(|| {
            self.leading_icon.map(|glyph| {
                let mark = icon(glyph, ICON).color(icon_color);
                if self.disabled {
                    mark
                } else {
                    mark.group_color(theme.text)
                }
            })
        });
        item = item.children(leading.map(El::a11y_hidden));
        if let Some(detail) = self.detail.take() {
            item = item.child(
                text(detail)
                    .key("detail")
                    .font(theme.mono_micro)
                    .color(theme.faint)
                    .a11y_hidden(),
            );
        }
        // The check comes and goes with selection; keys keep the trailing
        // slot after it from taking over its identity.
        if self.emphasis.is_selected() {
            item = item.child(
                icon(&CHECK, ICON_SMALL)
                    .key("check")
                    .color(theme.accent_text)
                    .a11y_hidden(),
            );
        }
        if let Some(mut trailing) = self.trailing.take() {
            if trailing.key_ref().is_none() {
                trailing.set_key("trailing");
            }
            item = item.child(trailing);
        }
        if self.disabled {
            item.layer_opacity(0.50)
        } else if let Some(press) = self.press.take() {
            press(item)
        } else {
            item
        }
    }

    /// Builds the list row element against `theme`.
    ///
    /// A row without a press handler gets no hover wash or focus stop: it
    /// looked and tabbed like a control that then did nothing.
    pub fn build(mut self, theme: &Theme) -> El {
        let labels = self.labels(theme);
        let item = self.frame(theme).child(labels);
        self.decorate(item, theme)
    }
}
