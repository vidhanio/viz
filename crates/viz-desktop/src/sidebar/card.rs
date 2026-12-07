//! Compact sidebar threads, zero-shift hover quick actions, and inline
//! rename.

use std::time::Duration;

use rune::{Color, El, Key, KeyEvent, Tx, col, icon, row, text, text_input};
use rune_kit::{IconButtonVariant, Placement};
use viz_client::protocol::{Attention, Shelf, ThreadStatus, ThreadSummary, TriageAction};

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
pub(super) fn thread_card(
    s: &Desktop,
    outline: &SidebarOutline,
    thread: &ThreadSummary,
    shelf: Shelf,
    window_width: f32,
    t: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let m = &s.model;
    let now = m.clock_ms();
    let id = thread.id;
    let selected = outline.open == Some(id);
    let key = format!("thread-{id}");
    let project = thread
        .project
        .as_deref()
        .and_then(|path| m.cache().project(path));
    let renaming = m
        .sidebar
        .inline_rename
        .as_ref()
        .is_some_and(|edit| edit.thread == id);
    let allow_actions = m.connected() && !renaming;

    let menu_target = crate::state::ContextMenuTarget::SidebarThread(id);
    menu::thread_context_menu(s, thread, menu_target, shelf, now, window_width, t, layer);

    let title = title_row(s, thread, shelf, selected, renaming, t);
    let status = row_status(thread, shelf, now, allow_actions, t);
    let identity = row()
        .w_full()
        .gap(S6)
        .center_y()
        .child(ui::project_mark(project, ICON_MD, t))
        .child(title.grow(1.0).shrink().min_w(0.0))
        .children(status);
    let row3 = card_meta::metadata_row(thread, project, selected, t);

    let fill = if selected {
        t.selected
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
        .hover(if selected { t.selected } else { t.hover_wash })
        .press(t.pressed_wash)
        .focusable(!renaming)
        .focus_ring(HAIRLINE, -HAIRLINE, t.accent)
        .child(identity)
        .child(row3);

    if shelf == Shelf::Settled && !selected {
        card = card.layer_opacity(0.82);
    }
    if thread.lifecycle.unread {
        card = card.description("Unread");
    }
    if !renaming {
        card = card.on_press_tx(move |s: &mut Desktop, tx| {
            s.sidebar_hover_card(None, Some(tx));
            s.select_thread(id, Some(tx));
        });
    }
    if m.connected() && !renaming {
        card = card.on_secondary_press(move |s: &mut Desktop, at, _| {
            s.sidebar_open_row_menu_at(menu_target, at.x, at.y);
        });
        card = card
            .hover_delays(HOVER_CARD_DELAY, Duration::ZERO)
            .on_hover_change(move |s: &mut Desktop, inside, tx| {
                if inside {
                    s.sidebar_hover_card(Some(id), Some(tx));
                } else if s.model.sidebar.hover_card == Some(id) {
                    s.sidebar_hover_card(None, Some(tx));
                }
            });
    }
    // Always wrap, even while renaming or offline: the wrapper's key is the
    // row's identity in the folding shelf stack, so dropping it would fold the
    // row shut and open a new one in its place.
    let hovered_preview =
        allow_actions && m.sidebar.hover_card == Some(id) && !m.sidebar.hover_blocked();
    hover_card::wrap_hover_card(
        format!("hover-card-{id}"),
        card,
        Placement::Right,
        hovered_preview,
        || hover_card::thread_preview(s, thread, now, t),
        t,
        layer,
    )
}

fn row_status(
    thread: &ThreadSummary,
    shelf: Shelf,
    now: i64,
    allow_actions: bool,
    t: &Theme,
) -> Option<El> {
    let rest = resting_status(thread, shelf, now, t);
    let actions = allow_actions
        .then(|| hover_actions(thread, shelf, now, t))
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

fn resting_status(thread: &ThreadSummary, shelf: Shelf, now: i64, t: &Theme) -> Option<El> {
    if shelf == Shelf::Working {
        let (mark, label, color) = match thread.attention {
            Some(Attention::Question) => (ui::dot(t.info), "Question".to_owned(), t.info),
            _ if thread.waiting_on > 0 && thread.status != ThreadStatus::Working => (
                icon(&ui::AGENT, 11.0).color(t.delegated).a11y_hidden(),
                if thread.waiting_on == 1 {
                    "1 task".to_owned()
                } else {
                    format!("{} tasks", thread.waiting_on)
                },
                t.delegated,
            ),
            _ => return Some(ui::radar(12.0, t.accent, t).a11y_hidden()),
        };
        return Some(
            row()
                .gap(S4)
                .center_y()
                .a11y_hidden()
                .child(mark)
                .child(text(label).font(t.mono_micro).color(color)),
        );
    }
    viz_transcript::present::relative_age(thread.updated_at, now)
        .map(|age| text(age).font(t.mono_micro).color(t.faint).a11y_hidden())
}

fn hover_actions(thread: &ThreadSummary, shelf: Shelf, _now: i64, t: &Theme) -> Option<El> {
    let id = thread.id;
    let action_btn =
        |glyph: &'static rune::Icon, label: &'static str, action: TriageAction, undo| {
            rune_kit::IconButton::new(glyph)
                .help(label)
                .variant(IconButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .on_press_tx(move |s: &mut Desktop, tx| {
                    s.sidebar_triage(id, action.clone(), undo, tx);
                })
                .build(&t.kit)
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

fn title_row(
    s: &Desktop,
    thread: &ThreadSummary,
    shelf: Shelf,
    selected: bool,
    renaming: bool,
    t: &Theme,
) -> El {
    if renaming {
        let input = text_input(&s.widgets.inline_rename, t.panel_row)
            .single_line()
            .key(INLINE_RENAME_INPUT)
            .label("Rename thread")
            .color(t.text_strong)
            .caret(t.text_strong, t.kit.selection())
            .no_focus_ring()
            .w_full()
            .on_edit(|s: &mut Desktop| &mut s.widgets.inline_rename)
            .on_input_change(|s: &mut Desktop, tx: &mut Tx| {
                let value = s.widgets.inline_rename.text.clone();
                s.sidebar_inline_rename_changed(value, tx);
            })
            .on_submit(|s: &mut Desktop, tx: &mut Tx| {
                s.sidebar_commit_inline_rename(tx);
            })
            .on_input_key(|s: &mut Desktop, ev: &KeyEvent, tx: &mut Tx| {
                if ev.key == Key::Escape {
                    s.sidebar_cancel_inline_rename(tx);
                    return true;
                }
                false
            })
            .on_focus_change(|s: &mut Desktop, focused, tx: &mut Tx| {
                if !focused && s.model.sidebar.inline_rename.is_some() {
                    s.sidebar_commit_inline_rename(tx);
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
            .fill(t.canvas)
            .border(HAIRLINE, t.accent)
            .child(input);
    }

    let dot_color = match thread.attention {
        Some(Attention::Question) if shelf != Shelf::Working => Some(t.info),
        Some(Attention::Failure) => Some(t.danger),
        Some(Attention::Unread) => Some(t.accent),
        None if thread.lifecycle.unread => Some(t.accent),
        Some(Attention::Question) | None => None,
    };
    let title_ink = if selected || thread.lifecycle.unread {
        t.text_strong
    } else {
        t.text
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
                .font(t.panel_row)
                .color(title_ink)
                .group_color(t.text_strong)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
}
