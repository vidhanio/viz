//! Compact sidebar threads, zero-shift hover quick actions, and inline
//! rename.

use std::time::Duration;

use rune::{Color, El, Key, KeyEvent, Tx, col, icon, row, text, text_input};
use rune_kit_core::{IconButtonVariant, Placement};
use viz_client::{
    protocol::{ThreadStatus, ThreadSummary, TriageAction},
    triage::{Attention, Shelf, ThreadTriage as _},
};

use super::{INLINE_RENAME_INPUT, card_meta, hover_card, menu};
use crate::{
    app::Desktop,
    state::{SidebarOutline, thread_title},
    theme::{HAIRLINE, ICON_MD, RADIUS_SM, RADIUS_XS, S2, S4, S6, S10, Size, Theme},
    ui,
};

/// Pointer rest delay before opening the right-anchored thread hover preview
/// card.
const HOVER_CARD_DELAY: Duration = Duration::from_millis(450);

/// Renders one flat triage row.
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one thread card composes its header, title, status, and hover actions"
)]
pub(super) fn thread_card(
    desktop: &Desktop,
    (owner, thread): (&viz_client::workspace::Owner, &ThreadSummary),
    outline: &SidebarOutline,
    shelf: Shelf,
    window_width: f32,
    theme: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let model = &desktop.model;
    let now = model.clock_ms();
    let id = thread.id;
    let selected = owner == model.core.owner() && outline.open == Some(id);
    let key = format!("thread-{id}");
    let project = thread
        .project
        .as_deref()
        .and_then(|path| model.core.replica(owner).project(path));
    let renaming = model
        .sidebar
        .inline_rename
        .as_ref()
        .is_some_and(|edit| edit.thread == id);
    let allow_actions = model.connected() && !renaming;

    let menu_target = crate::state::ContextMenuTarget::SidebarThread(id);
    menu::thread_context_menu(desktop, thread, menu_target, window_width, theme, layer);

    let title = title_row(desktop, thread, shelf, selected, renaming, theme);
    let status = row_status(thread, shelf, now, allow_actions, theme);
    let identity = row()
        .w_full()
        .gap(S6)
        .center_y()
        .child(ui::project_mark(project, ICON_MD, theme))
        .child(title.grow(1.0).shrink().min_w(0.0))
        .children(status);
    let row3 = card_meta::metadata_row(thread, project, selected, theme);

    let fill = if selected {
        theme.selected
    } else {
        Color::TRANSPARENT
    };

    let mut card = col()
        .key(&key)
        .role("treeitem")
        .label(thread_title(thread))
        .level(1)
        .w_full()
        .px(S10)
        .py(S6)
        .gap(S2)
        .radius(RADIUS_SM)
        .fill(fill)
        .hover_group()
        .hover(if selected {
            theme.selected
        } else {
            theme.hover_wash
        })
        .press(theme.pressed_wash)
        .focusable(!renaming)
        .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
        .child(identity)
        .child(row3);

    if shelf == Shelf::Settled && !selected {
        card = card.layer_opacity(0.82);
    }
    if thread.lifecycle.unread {
        card = card.description("Unread");
    }
    if !renaming {
        card = card.on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
            desktop.sidebar_hover_card(None, Some(tx));
            desktop.select_thread(id, Some(tx));
        });
    }
    if model.connected() && !renaming {
        card = card.on_secondary_press(move |desktop: &mut Desktop, at, _| {
            desktop.sidebar_open_row_menu_at(menu_target, at.x, at.y);
        });
        card = card
            .hover_delays(HOVER_CARD_DELAY, Duration::ZERO)
            .on_hover_change(move |desktop: &mut Desktop, inside, tx| {
                if inside {
                    desktop.sidebar_hover_card(Some(id), Some(tx));
                } else if desktop.model.sidebar.hover_card == Some(id) {
                    desktop.sidebar_hover_card(None, Some(tx));
                }
            });
    }
    // Always wrap, even while renaming or offline: the wrapper's key is the
    // row's identity in the folding shelf stack, so dropping it would fold the
    // row shut and open a new one in its place.
    let hovered_preview =
        allow_actions && model.sidebar.hover_card == Some(id) && !model.sidebar.hover_blocked();
    hover_card::wrap_hover_card(
        format!("hover-card-{id}"),
        card,
        Placement::Right,
        hovered_preview,
        || hover_card::thread_preview(desktop, thread, theme),
        theme,
        layer,
    )
}

fn row_status(
    thread: &ThreadSummary,
    shelf: Shelf,
    now: i64,
    allow_actions: bool,
    theme: &Theme,
) -> Option<El> {
    let rest = resting_status(thread, shelf, now, theme);
    let actions = allow_actions
        .then(|| hover_actions(thread, shelf, theme))
        .flatten();
    match (rest, actions) {
        (Some(rest), Some(actions)) => Some(
            row()
                .key("row1-slot")
                .h(18.0)
                .min_w(18.0)
                .center_y()
                .justify_end()
                .child(rest.group_opacity(1.0, 0.0))
                .child(
                    row()
                        .key("row1-actions")
                        .pin(None, Some(0.0), Some(0.0), Some(0.0))
                        .center_y()
                        .group_opacity(0.0, 1.0)
                        .child(actions),
                ),
        ),
        (Some(rest), None) => Some(row().key("row1-rest").h(18.0).center_y().child(rest)),
        (None, Some(actions)) => Some(
            row()
                .key("row1-actions")
                .h(18.0)
                .center_y()
                .group_opacity(0.0, 1.0)
                .child(actions),
        ),
        (None, None) => None,
    }
}

fn resting_status(thread: &ThreadSummary, shelf: Shelf, now: i64, theme: &Theme) -> Option<El> {
    if shelf == Shelf::Working {
        let (mark, label, color) = match thread.attention() {
            Some(Attention::Question) => (ui::dot(theme.info), "Question".to_owned(), theme.info),
            _ if thread.waiting_on > 0 && thread.status != ThreadStatus::Working => (
                icon(&ui::AGENT, 11.0).color(theme.delegated).a11y_hidden(),
                if thread.waiting_on == 1 {
                    "1 task".to_owned()
                } else {
                    format!("{} tasks", thread.waiting_on)
                },
                theme.delegated,
            ),
            _ => return Some(ui::radar(12.0, theme.accent, theme).a11y_hidden()),
        };
        return Some(
            row()
                .gap(S4)
                .center_y()
                .a11y_hidden()
                .child(mark)
                .child(text(label).font(theme.mono_micro).color(color)),
        );
    }
    viz_transcript::present::relative_age(thread.updated_at, now).map(|age| {
        text(age)
            .font(theme.mono_micro)
            .color(theme.faint)
            .a11y_hidden()
    })
}

fn hover_actions(thread: &ThreadSummary, shelf: Shelf, theme: &Theme) -> Option<El> {
    let id = thread.id;
    let action_btn =
        |glyph: &'static rune::Icon, label: &'static str, action: TriageAction, undo| {
            rune_kit_core::IconButton::new(glyph)
                .help(label)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.sidebar_triage(id, action.clone(), undo, tx);
                })
                .build(&theme.kit)
                .key(format!("quick-{label}-{id}"))
        };
    match shelf {
        Shelf::Settled => Some(action_btn(
            &ui::ROTATE_CCW,
            "Reopen",
            TriageAction::Reopen,
            None,
        )),
        Shelf::Working => None,
        Shelf::Active | Shelf::Archived => Some(action_btn(
            &ui::CIRCLE_CHECK,
            "Settle",
            TriageAction::Settle,
            Some("Thread settled"),
        )),
    }
}

#[expect(
    clippy::fn_params_excessive_bools,
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "one title row composes its icon, title, badges, and attention mark"
)]
fn title_row(
    desktop: &Desktop,
    thread: &ThreadSummary,
    shelf: Shelf,
    selected: bool,
    renaming: bool,
    theme: &Theme,
) -> El {
    if renaming {
        let input = text_input(&desktop.widgets.inline_rename, theme.panel_row)
            .single_line()
            .key(INLINE_RENAME_INPUT)
            .label("Rename thread")
            .color(theme.text_strong)
            .caret(theme.text_strong, theme.kit.selection())
            .no_focus_ring()
            .w_full()
            .on_edit(|desktop: &mut Desktop| &mut desktop.widgets.inline_rename)
            .on_input_change(|desktop: &mut Desktop, tx: &mut Tx| {
                let value = desktop.widgets.inline_rename.text.clone();
                desktop.sidebar_inline_rename_changed(value, tx);
            })
            .on_submit(|desktop: &mut Desktop, tx: &mut Tx| {
                desktop.sidebar_commit_inline_rename(tx);
            })
            .on_input_key(|desktop: &mut Desktop, ev: &KeyEvent, tx: &mut Tx| {
                if ev.key == Key::Escape {
                    desktop.sidebar_cancel_inline_rename(tx);
                    return true;
                }
                false
            })
            .on_focus_change(|desktop: &mut Desktop, focused, tx: &mut Tx| {
                if !focused && desktop.model.sidebar.inline_rename.is_some() {
                    desktop.sidebar_commit_inline_rename(tx);
                }
            });
        // The field is taller than the title line; the negative margin keeps
        // the row's height unchanged so entering and leaving rename does not
        // move the rows below.
        return row()
            .key("row2-rename")
            .w_full()
            .h(22.0)
            .my(-1.5)
            .px(S4)
            .center_y()
            .radius(RADIUS_XS)
            .fill(theme.canvas)
            .border(HAIRLINE, theme.accent)
            .child(input);
    }

    let dot_color = match thread.attention() {
        Some(Attention::Question) if shelf != Shelf::Working => Some(theme.info),
        Some(Attention::Failure) => Some(theme.danger),
        Some(Attention::Unread) => Some(theme.accent),
        None if thread.lifecycle.unread => Some(theme.accent),
        Some(Attention::Question) | None => None,
    };
    let title_ink = if selected || thread.lifecycle.unread {
        theme.text_strong
    } else {
        theme.text
    };
    row()
        .key("row2")
        .min_h(19.0)
        .gap(S6)
        .center_y()
        .a11y_hidden()
        // Keyed so the title keeps its identity when the dot comes or goes,
        // rather than inheriting the dot's position and accent fill.
        .children(dot_color.map(|color| ui::dot(color).key("dot")))
        .child(
            text(thread_title(thread))
                .key("title")
                .font(theme.panel_row)
                .color(title_ink)
                .group_color(theme.text_strong)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
}
