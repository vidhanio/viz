//! Thread toolbar.

use rune::{El, icon, row, text};
use rune_kit_core::shell::Toolbar;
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
#[expect(
    clippy::too_many_lines,
    reason = "the window toolbar composes its title, pane controls, and overlays in one bar"
)]
pub fn toolbar(desktop: &Desktop, theme: &'static Theme, overlays: &mut Vec<El>) -> Toolbar {
    let model = &desktop.model;
    let switch = motion_switch(model.selection.switch);
    let mut toolbar = Toolbar::new().center(ui::drag_guard("toolbar-drag-guard").pin(
        Some(0.0),
        Some(0.0),
        Some(0.0),
        Some(0.0),
    ));
    if crate::home::is_active(model) {
        return toolbar;
    }
    let page = model
        .selection
        .selected()
        .map_or_else(|| "title-none".to_owned(), |id| format!("title-{id}"));
    let mut entering = title(desktop, theme)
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
    let title = if desktop.widgets.sidebar_pane.is_open() {
        title.ml(READING_INSET - TOOLBAR_PAD)
    } else {
        toolbar = toolbar.leading(sidebar::new_thread_button(desktop, Size::Default, theme));
        title
    };
    let mut toolbar = toolbar.leading(title);
    if model.selection.selected().is_none() && model.project_path().is_none() {
        return toolbar;
    }
    if let Some(checkout) = git::toolbar::thread(desktop, theme, overlays) {
        toolbar = toolbar.trailing(checkout);
    }
    if let Some(status) = &model.git.status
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
                .hover(theme.hover_wash)
                .press(theme.pressed_wash)
                .focusable(true)
                .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
                .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
                    desktop.inspector_open_pane(tx);
                })
                .child(git::stat(status.changes.stats, theme)),
        );
    }
    if model.selection.selected().is_some() {
        toolbar = toolbar.trailing(
            rune_kit_core::IconButton::new(&ui::PANEL_RIGHT)
                .help("Toggle inspector")
                .shortcut(Bind::Inspector.label())
                .variant(rune_kit_core::IconButtonVariant::GhostMuted)
                .control_size(Size::Small.kit())
                .expanded(desktop.widgets.inspector_pane.is_open())
                .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
                    desktop.inspector_toggle_pane(tx);
                })
                .build(&theme.kit)
                .a11y_value(if desktop.widgets.inspector_pane.is_open() {
                    "Open"
                } else {
                    "Closed"
                })
                .key(crate::inspector::ANCHOR),
        );
    }
    toolbar
}

fn project_mark(project: &viz_client::protocol::Project, theme: &Theme) -> El {
    row()
        .key("header-project")
        .center_y()
        .gap(S8)
        .child(ui::project_mark(Some(project), 18.0, theme))
        .child(
            text(&project.name)
                .font(theme.ui_medium)
                .color(theme.muted)
                .max_w(128.0)
                .truncate(),
        )
        .child(
            icon(&ui::CHEVRON, ICON_SMALL)
                .color(theme.faint)
                .a11y_hidden(),
        )
}

fn title_text(label: &str, theme: &Theme) -> El {
    text(label)
        .key("title")
        .font(theme.title)
        .color(theme.text)
        .min_w(0.0)
        .truncate()
        .shrink()
        .help_when_truncated(label)
}

fn title(desktop: &Desktop, theme: &Theme) -> El {
    let model = &desktop.model;
    let group = row()
        .key("header-title")
        .min_w(0.0)
        .shrink()
        .gap(S8)
        .center_y();
    let Some(id) = model.selection.selected() else {
        return title_text("viz", theme);
    };
    let thread = model.summary(id);
    let mark = model.project().map(|project| project_mark(project, theme));
    // Keyed so the marks keep their identity as the project mark and parent
    // breadcrumb come and go between threads.
    let harness = ui::harness_mark(
        thread.map(|thread| (thread.harness.as_str(), thread.harness_name.as_str())),
        false,
        theme,
    )
    .key("header-harness");
    let title = title_text(model.title(id), theme);
    let with_menu = |el: El| {
        if model.connected() {
            el.on_secondary_press(move |desktop: &mut Desktop, at, _| {
                desktop.sidebar_open_row_menu_at(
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
            *parent != id || env.is_some_and(|env| Some(env) != model.core.environment())
        })
    else {
        return with_menu(group.children(mark).child(harness).child(title));
    };
    with_menu(
        group
            .child(breadcrumb(desktop, parent, environment, theme))
            .child(
                icon(&ui::CHEVRON, ICON_SMALL)
                    .key("header-parent-chevron")
                    .color(theme.faint)
                    .a11y_hidden(),
            )
            .children(mark)
            .child(harness)
            .child(title),
    )
}

/// The link back to a subagent's parent: its harness mark and title, or the
/// parent's environment name when it runs elsewhere.
fn breadcrumb(desktop: &Desktop, parent: ThreadId, environment: Option<&str>, theme: &Theme) -> El {
    let model = &desktop.model;
    let remote = environment.filter(|env| Some(*env) != model.core.environment());
    let label = remote.unwrap_or_else(|| model.title(parent)).to_owned();
    let mark = remote.is_none().then(|| {
        ui::harness_mark(
            model
                .summary(parent)
                .map(|thread| (thread.harness.as_str(), thread.harness_name.as_str())),
            false,
            theme,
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
        .focus_ring(HAIRLINE, S2, theme.accent)
        .on_press(move |desktop: &mut Desktop, tx: &mut rune::Tx| {
            desktop.timeline_open_thread_link(parent, target.clone(), tx);
        })
        .children(mark)
        .child(
            text(&label)
                .key("label")
                .font(theme.title)
                .color(theme.muted)
                .group_color(theme.text)
                .min_w(0.0)
                .truncate()
                .shrink()
                .help_when_truncated(label)
                .a11y_hidden(),
        )
}
