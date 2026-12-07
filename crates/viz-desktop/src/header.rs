//! Thread toolbar.

use rune::{El, icon, row, text};
use rune_kit::shell::Toolbar;
use viz_client::protocol::ThreadId;

use crate::{
    app::{Desktop, motion_switch},
    git,
    keymap::Bind,
    motion::{Switch, TITLE_ENTER_DELAY, TRAVEL_TITLE},
    sidebar,
    theme::{HAIRLINE, ICON_SMALL, RADIUS_SM, READING_INSET, S2, S6, S8, Size, TOOLBAR_PAD, Theme},
    ui,
};

/// The widest the parent's title gets in a subagent's breadcrumb.
const BREADCRUMB_MAX: f32 = 272.0;

/// Visible chat header height below the window chrome.
pub const CHAT_HEADER_HEIGHT: f32 = 44.0;

/// The toolbar. Its title is keyed per thread inside its own clip, so it
/// moves with the transcript when the thread changes.
pub fn toolbar(s: &Desktop, t: &'static Theme, overlays: &mut Vec<El>) -> Toolbar {
    let m = &s.model;
    let switch = motion_switch(m.selection.switch);
    let mut toolbar = Toolbar::new().center(ui::drag_guard("toolbar-drag-guard").pin(
        Some(0.0),
        Some(0.0),
        Some(0.0),
        Some(0.0),
    ));
    if crate::home::is_active(m) {
        return toolbar;
    }
    let page = m
        .selection
        .selected()
        .map_or_else(|| "title-none".to_owned(), |id| format!("title-{id}"));
    let mut entering = title(s, t)
        .key(page)
        .transition(switch.title_enter(TRAVEL_TITLE));
    if switch != Switch::Cut {
        entering = entering.enter_delay(TITLE_ENTER_DELAY);
    }
    let title = row()
        .key("title-pane")
        .h(CHAT_HEADER_HEIGHT)
        .center_y()
        .min_w(0.0)
        .shrink()
        .clip_rounded(0.0)
        .child_exit(switch.title_exit(TRAVEL_TITLE))
        .child(entering);
    let title = if s.widgets.sidebar_pane.is_open() {
        title.ml(READING_INSET - TOOLBAR_PAD)
    } else {
        toolbar = toolbar.leading(sidebar::new_thread_button(s, Size::Default, t));
        title
    };
    let mut toolbar = toolbar.leading(title);
    if m.selection.selected().is_none() && m.project_path().is_none() {
        return toolbar;
    }
    if let Some(checkout) = git::toolbar::thread(s, t, overlays) {
        toolbar = toolbar.trailing(checkout);
    }
    if let Some(status) = &m.git.status
        && (status.changes.stats.added > 0 || status.changes.stats.removed > 0)
    {
        toolbar = toolbar.trailing(
            row()
                .key("git-stat-trigger")
                .role("button")
                .label("Show changes in inspector")
                .help("Show changes in inspector")
                .h(Size::Small.height())
                .px(S6)
                .center_y()
                .radius(RADIUS_SM)
                .hover(t.hover_wash)
                .press(t.pressed_wash)
                .focusable(true)
                .focus_ring(HAIRLINE, -HAIRLINE, t.accent)
                .on_press_tx(|s: &mut Desktop, tx| s.inspector_open_pane(tx))
                .child(git::stat(status.changes.stats, t)),
        );
    }
    if m.selection.selected().is_some() {
        toolbar = toolbar.trailing(
            rune_kit::IconButton::new(&ui::PANEL_RIGHT)
                .help("Toggle inspector")
                .shortcut(Bind::Inspector.label())
                .variant(rune_kit::IconButtonVariant::GhostMuted)
                .control_size(Size::Small.kit())
                .expanded(s.widgets.inspector_pane.is_open())
                .on_press_tx(|s: &mut Desktop, tx| s.inspector_toggle_pane(tx))
                .build(&t.kit)
                .a11y_value(if s.widgets.inspector_pane.is_open() {
                    "Open"
                } else {
                    "Closed"
                })
                .key(crate::inspector::ANCHOR),
        );
    }
    toolbar
}

fn project_mark(project: &viz_client::protocol::Project, t: &Theme) -> El {
    row()
        .key("header-project")
        .center_y()
        .gap(S8)
        .child(ui::project_mark(Some(project), 18.0, t))
        .child(
            text(&project.name)
                .font(t.ui_medium)
                .color(t.muted)
                .max_w(128.0)
                .truncate(),
        )
        .child(icon(&ui::CHEVRON, ICON_SMALL).color(t.faint).a11y_hidden())
}

fn title_text(label: &str, t: &Theme) -> El {
    text(label)
        .key("title")
        .font(t.title)
        .color(t.text)
        .min_w(0.0)
        .truncate()
        .shrink()
        .help_when_truncated(label)
}

fn title(s: &Desktop, t: &Theme) -> El {
    let m = &s.model;
    let group = row()
        .key("header-title")
        .min_w(0.0)
        .shrink()
        .gap(S8)
        .center_y();
    let Some(id) = m.selection.selected() else {
        return title_text("viz", t);
    };
    let thread = m.summary(id);
    let mark = m.project().map(|project| project_mark(project, t));
    // Keyed so the marks keep their identity as the project mark and parent
    // breadcrumb come and go between threads.
    let harness = ui::harness_mark(
        thread.map(|thread| (thread.harness.as_str(), thread.harness_name.as_str())),
        false,
        t,
    )
    .key("header-harness");
    let title = title_text(m.title(id), t);
    let with_menu = |el: El| {
        if m.connected() {
            el.on_secondary_press(move |s: &mut Desktop, at, _| {
                s.sidebar_open_row_menu_at(
                    crate::state::ContextMenuTarget::HeaderThread(id),
                    at.x,
                    at.y,
                );
            })
        } else {
            el
        }
    };
    let Some((parent, environment)) = thread
        .and_then(|thread| {
            thread
                .parent
                .map(|parent| (parent, thread.parent_environment.as_deref()))
        })
        .filter(|(parent, env)| {
            *parent != id || env.is_some_and(|env| Some(env) != m.connection.environment.as_deref())
        })
    else {
        return with_menu(group.children(mark).child(harness).child(title));
    };
    with_menu(
        group
            .child(breadcrumb(s, parent, environment, t))
            .child(
                icon(&ui::CHEVRON, ICON_SMALL)
                    .key("header-parent-chevron")
                    .color(t.faint)
                    .a11y_hidden(),
            )
            .children(mark)
            .child(harness)
            .child(title),
    )
}

/// The link back to a subagent's parent: its harness mark and title, or the
/// parent's environment name when it runs elsewhere.
fn breadcrumb(s: &Desktop, parent: ThreadId, environment: Option<&str>, t: &Theme) -> El {
    let m = &s.model;
    let remote = environment.filter(|env| Some(*env) != m.connection.environment.as_deref());
    let label = remote.unwrap_or_else(|| m.title(parent)).to_owned();
    let mark = remote.is_none().then(|| {
        ui::harness_mark(
            m.summary(parent)
                .map(|thread| (thread.harness.as_str(), thread.harness_name.as_str())),
            false,
            t,
        )
        .key("mark")
    });
    let target = remote.map(str::to_owned);
    row()
        .key("header-parent")
        .role("link")
        .label(format!("Back to {label}"))
        .min_w(0.0)
        .max_w(BREADCRUMB_MAX)
        .shrink()
        .gap(S8)
        .center_y()
        .hover_group()
        .focusable(true)
        .focus_ring(HAIRLINE, S2, t.accent)
        .on_press_tx(move |s: &mut Desktop, tx| {
            s.timeline_open_thread_link(parent, target.clone(), tx);
        })
        .children(mark)
        .child(
            text(&label)
                .key("label")
                .font(t.title)
                .color(t.muted)
                .group_color(t.text)
                .min_w(0.0)
                .truncate()
                .shrink()
                .help_when_truncated(label)
                .a11y_hidden(),
        )
}
