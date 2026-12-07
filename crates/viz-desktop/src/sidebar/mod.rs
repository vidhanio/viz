//! Unified thread-triage sidebar: titlebar chrome, search & utility bar,
//! project filter combobox, triage shelves (Drafts, Working, Active, Snoozed,
//! Settled), hover preview cards, context menus, and environments footer.

mod actions;
mod card;
mod card_meta;
mod draft;
mod filter;
mod footer;
mod hover_card;
pub use hover_card::{thread_preview, wrap_hover_card};
mod menu;
mod ops;
pub use ops::{INLINE_RENAME_INPUT, PROJECT_FILTER_INPUT, PROJECT_FILTER_LIST};
mod shelves;

use rune::{El, TextStyle, col, row, text};
use rune_kit::{ButtonVariant, IconButtonVariant};
use viz_client::triage::ThreadTriage as _;

use crate::{
    app::Desktop,
    keymap::Bind,
    state::ProjectFilter,
    theme::{
        HAIRLINE, RADIUS_CONTROL, S2, S4, S6, S8, S12, SIDEBAR_PAD, Size, TOOLBAR_HEIGHT, Theme,
    },
    ui::{self, ScrollMode},
};

/// Builds the unified triage workspace sidebar and mounts its overlays into
/// `layer`.
pub fn sidebar(
    desktop: &Desktop,
    titlebar_inset: f32,
    window_width: f32,
    theme: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let outline = &desktop.widgets.sidebar_outline;

    let titlebar = titlebar_wordmark(titlebar_inset, theme);
    let action_bar = utility_bar(desktop, theme, layer);
    let filter_chip = active_filter_chip(desktop, theme);
    let body = ui::scroll_viewport(
        "sidebar-scroll",
        ScrollMode::Top,
        shelves::primary_shelves(desktop, outline, window_width, theme, layer).pb(S12),
        theme,
    );
    let settled = shelves::settled_drawer(desktop, outline, window_width, theme, layer);
    let bottom = footer::footer(desktop, theme, layer);

    let mut root = col()
        .key("sidebar")
        .w_full()
        .h_full()
        .min_h(0.0)
        .child(titlebar)
        .child(action_bar);
    if let Some(chip) = filter_chip {
        root = root.child(chip);
    }
    root.child(body).child(settled).child(bottom)
}

/// Mounts sidebar confirmation, rename dialogs, and header-triggered thread
/// context menus independently of whether the sidebar is visible.
pub fn overlays(desktop: &Desktop, window_width: f32, theme: &Theme, layer: &mut Vec<El>) {
    if let Some(context) = &desktop.model.sidebar.menu
        && let crate::state::ContextMenuTarget::HeaderThread(id) = context.target
        && let Some(thread) = desktop.model.summary(id)
    {
        let now = desktop.model.clock_ms();
        let shelf = thread.shelf();
        menu::thread_context_menu(
            desktop,
            thread,
            context.target,
            shelf,
            now,
            window_width,
            theme,
            layer,
        );
    }
    actions::dialog(desktop, theme, layer);
}

/// New thread icon button used in Row 2 while the sidebar is open and in the
/// main toolbar while the sidebar is collapsed.
pub fn new_thread_button(desktop: &Desktop, size: Size, theme: &Theme) -> El {
    let model = &desktop.model;
    rune_kit::IconButton::new(&ui::COMPOSE)
        .help("New thread")
        .variant(IconButtonVariant::GhostMuted)
        .control_size(size.kit())
        .shortcut(Bind::NewThread.label())
        .disabled(!model.connected() || model.selection.new_thread().is_some())
        .on_press_tx(|desktop: &mut Desktop, tx| desktop.sidebar_new_thread(tx))
        .build(&theme.kit)
        .key("new-thread")
}

/// Row 1 titlebar band (`viz` wordmark sitting directly beside `SplitView`'s
/// `PanelLeft` toggle button).
fn titlebar_wordmark(titlebar_inset: f32, theme: &Theme) -> El {
    let lights = if titlebar_inset > 0.0 {
        titlebar_inset + S8
    } else {
        S12
    };
    let toggle_side = Size::Compact.height();
    let wordmark_left = lights + toggle_side + S8;
    let wordmark_style = TextStyle {
        size: 13.0,
        weight: 600.0,
        line_height: 18.0,
        ..theme.panel_row
    };
    row()
        .key("sidebar-wordmark")
        .pin(
            Some(-SIDEBAR_PAD),
            Some(-TOOLBAR_HEIGHT),
            Some(-SIDEBAR_PAD),
            None,
        )
        .h(TOOLBAR_HEIGHT)
        .pl(wordmark_left)
        .pr(S12)
        .center_y()
        .a11y_hidden()
        .child(text("viz").font(wordmark_style).color(theme.text_strong))
}

/// Row 2 search trigger button and right-aligned utility icon buttons
/// (`Filter by project`, `Add project`, `New thread`).
fn utility_bar(desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) -> El {
    let model = &desktop.model;
    filter::combobox(desktop, theme, layer);

    let add_project = rune_kit::IconButton::new(&ui::FOLDER_PLUS)
        .help("Add project")
        .variant(IconButtonVariant::GhostMuted)
        .control_size(Size::Compact.kit())
        .disabled(!model.connected())
        .on_press_tx(|desktop: &mut Desktop, tx| {
            desktop.project_pick_folder(tx);
        })
        .build(&theme.kit)
        .key("add-project");

    row()
        .key("sidebar-action-bar")
        .w_full()
        .h(32.0)
        .mb(S6)
        .gap(S4)
        .center_y()
        .child(search_trigger(theme))
        .child(
            row()
                .gap(S2)
                .center_y()
                .child(filter_trigger(desktop, theme))
                .child(add_project)
                .child(new_thread_button(desktop, Size::Compact, theme)),
        )
}

fn search_trigger(theme: &Theme) -> El {
    let button = rune_kit::Button::new("Search")
        .icon(&ui::SEARCH)
        .variant(ButtonVariant::GhostMuted)
        .control_size(Size::Compact.kit())
        .on_press_tx(|desktop: &mut Desktop, tx| {
            desktop.palette_toggle(tx);
        })
        .build(&theme.kit)
        .key("sidebar-search-trigger")
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .justify_start();
    ui::with_tooltip(button, "Search", Some(&Bind::Palette.label()))
}

fn filter_trigger(desktop: &Desktop, theme: &Theme) -> El {
    let model = &desktop.model;
    let filtered = model.sidebar.project_filter != ProjectFilter::All;
    let filter_active = filtered || model.sidebar.filter_open;
    let filter_tip = match &model.sidebar.project_filter {
        ProjectFilter::All => "Filter by project".to_owned(),
        ProjectFilter::NoProject => "Filtered: No project".to_owned(),
        ProjectFilter::Project(path) => {
            let name = model
                .cache
                .project(path)
                .map_or(path.as_str(), |project| project.name.as_str());
            format!("Filtered: {name}")
        }
    };
    let button = rune_kit::IconButton::new(&ui::LIST_FILTER)
        .label(filter_tip.clone())
        .help(filter_tip)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(Size::Compact.kit())
        .on_press_tx(|desktop: &mut Desktop, tx| {
            desktop.sidebar_toggle_project_filter(tx);
        })
        .build(&theme.kit)
        .key(filter::FILTER_TRIGGER_KEY)
        .expanded(model.sidebar.filter_open);
    if filter_active {
        button
            .fill(ui::toggle_tint(theme.accent, theme))
            .hover(theme.accent.alpha(0.20))
            .color(theme.accent_text)
    } else {
        button
    }
}

fn active_filter_chip(desktop: &Desktop, theme: &Theme) -> Option<El> {
    let (mark, name) = filter::active_chip_parts(desktop, theme)?;
    Some(
        row()
            .key("sidebar-active-filter")
            .w_full()
            .h(26.0)
            .mb(S6)
            .px(S8)
            .gap(S6)
            .center_y()
            .radius(RADIUS_CONTROL)
            .fill(theme.surface_recessed)
            .border(HAIRLINE, theme.hairline)
            .child(mark)
            .child(
                text(name)
                    .font(theme.small_medium)
                    .color(theme.text_strong)
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .truncate(),
            )
            .child(
                rune_kit::IconButton::new(&ui::CLOSE)
                    .help("Clear filter")
                    .variant(IconButtonVariant::GhostMuted)
                    .control_size(Size::Tiny.kit())
                    .on_press_tx(|desktop: &mut Desktop, tx| {
                        tx.instant();
                        desktop.sidebar_set_project_filter(ProjectFilter::All, tx);
                    })
                    .build(&theme.kit)
                    .key("clear-project-filter"),
            ),
    )
}
