//! viz desktop app: threads in a sidebar, the selected one's timeline,
//! and a composer, in viz's own theme (`theme`) through `rune-kit`. `viz
//! desktop` opens the window; `viz desktop --snap out.png --scene <name>`
//! renders a scene headless.
//!
//! Architecture: `Desktop` holds client replica + transient UI state
//! (`model/`) and Rune widget controllers, talking directly to
//! [`viz_client::SessionHandle`] and [`viz_client::Client`].
//!
//! UI rules:
//!
//! - Layout: shell slots for sidebar, main (timeline + composer), details,
//!   diff, and overlays (menus, palette, dialogs, toasts).
//! - Visuals come from `theme` tokens and `ui` components, derived strictly
//!   from the configured base16 scheme in a flat, sans-serif style with crisp
//!   hairline borders and no blur, glow, or drop shadows. Icons are Lucide,
//!   full-color Material filetype badges, and monochrome harness marks.
//! - Motion: tokens and reusable primitives live in `motion`. Every spring is
//!   critically damped (zero bounce) and preserves velocity on mid-flight
//!   interruption; Reduce Motion removes spatial travel and stops live loops.

mod app;
mod attachments;
mod composer;
mod config;
mod git;
mod header;
mod home;
mod model;
mod model_picker;
mod motion;
mod palette;
mod platform;
mod prefs;
mod projects;
mod requests;
mod scenes;
mod shell;
mod sidebar;
mod theme;
mod timeline;
mod ui;

use std::{
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};

use rune::{App, AppSpec, Chrome, Cx, El, ImageCache, Key, KeyEvent, Tx, col, el, row};
use viz_client::{
    Endpoint, SessionHandle,
    protocol::{ClientInfo, ClientKind},
};
use viz_config::Component;

use crate::{
    app::Desktop,
    config::DesktopConfig,
    model::{PaletteSearch, WINDOW_SIZE},
    shell::ShellSlots,
    theme::Theme,
};

/// Longest a headless run waits for the first connection attempt before
/// rendering.
const HEADLESS_CONNECT_WAIT: Duration = Duration::from_secs(5);

fn view(s: &Desktop, cx: &mut Cx<Desktop>) -> El {
    let reduced = cx.is_reduced_motion();
    let t = Theme::get(cx.system_dark());
    let (window_width, window_height) = cx.window_size();
    let window = [window_width, window_height];
    s.widgets.last_dark.set(t.k.dark);
    cx.help_look(t.help_look());
    let mut overlays = Vec::new();
    let main = if home::is_active(&s.model) {
        col()
            .key("main")
            .w_full()
            .h_full()
            .min_h(0.0)
            .child(home::view(s, window, t, &mut overlays))
    } else {
        let details = git::details_card::pane(s, t, &mut overlays);
        let sidebar_width = if s.widgets.sidebar_pane.is_open() {
            s.widgets.sidebar_pane.width()
        } else {
            0.0
        };
        let content_width = window_width - sidebar_width;
        match details {
            Some(details) if content_width < 720.0 => col()
                .w_full()
                .h_full()
                .min_h(0.0)
                .child(
                    ui::list_row("back-to-conversation", "Back to conversation")
                        .leading_icon(&ui::ARROW_LEFT)
                        .on_press_tx(|s: &mut Desktop, tx| {
                            s.git_toggle_details(tx);
                        })
                        .build(t),
                )
                .child(ui::rule(t))
                .child(details.w_full().grow(1.0).shrink())
                .children(composer::composer(s, window, t, &mut overlays)),
            details => {
                let conversation = col()
                    .key("main")
                    .w_full()
                    .h_full()
                    .min_h(0.0)
                    .child(timeline::timeline(s, t, &mut overlays))
                    .children(composer::composer(s, window, t, &mut overlays));
                if let Some(details) = details {
                    row()
                        .w_full()
                        .h_full()
                        .min_h(0.0)
                        .child(conversation.min_w(0.0).grow(1.0).shrink())
                        .child(el().w(1.0).h_full().fill(t.hairline).a11y_hidden())
                        .child(details.w(280.0))
                } else {
                    conversation
                }
            }
        }
    };
    let sidebar = sidebar::sidebar(s, cx.titlebar_inset(), window_width, t, &mut overlays);
    let toolbar = header::toolbar(s, t, &mut overlays);
    sidebar::overlays(s, window_width, t, &mut overlays);
    palette::mount(s, t, &mut overlays);
    composer::attachments::lightbox(s, window, reduced, t, &mut overlays);
    timeline::file_preview::modal(s, window, reduced, t, &mut overlays);
    let slots = ShellSlots {
        sidebar,
        toolbar,
        main,
        overlays,
    };
    shell::build(s, slots, cx.titlebar_inset(), reduced, t)
}

const fn has_blocking_overlay(model: &model::Model) -> bool {
    model.composer.open_picker.is_some()
        || model.composer.lightbox.is_some()
        || model.timeline.file_preview.is_some()
        || model.git.popup.is_some()
        || model.sidebar.edit.is_some()
}

fn on_key(s: &mut Desktop, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if ev.is_command('k') && !ev.mods.shift && !ev.mods.alt {
        s.palette_toggle(tx);
        return true;
    }
    if s.model.palette.open {
        return false;
    }
    if model_picker::shortcut(s, ev, tx) {
        return true;
    }
    if has_blocking_overlay(&s.model) {
        return false;
    }
    if ev.is_command('p') && ev.mods.shift && !ev.mods.alt && home::is_active(&s.model) {
        s.toggle_home_project_picker(tx);
        return true;
    }
    if ev.is_command('n') && ev.mods.alt && !ev.mods.shift && s.model.connected() {
        s.start_without_project(tx);
        return true;
    }
    if ev.mods.shift || ev.mods.alt {
        return false;
    }
    if ev.is_command('b')
        && !(s.widgets.draft.focused && s.widgets.draft.anchor != s.widgets.draft.focus)
    {
        s.sidebar_toggle_pane(tx);
        return true;
    }
    if ev.is_command('[') {
        s.go_back(tx);
        return true;
    }
    if ev.is_command(']') {
        s.go_forward(tx);
        return true;
    }
    if ev.is_command('n') {
        s.sidebar_new_thread(tx);
        return true;
    }
    if ev.is_command('.') && s.model.busy() {
        s.composer_abort(tx);
        return true;
    }
    for digit in 1_u8..=9 {
        let ch = char::from(b'0' + digit);
        if ev.is_command(ch) {
            s.sidebar_jump_to_index(usize::from(digit - 1), crate::model::time::now_ms(), tx);
            return true;
        }
    }
    if ev.key == Key::Function(2)
        && !ev.mods.ctrl
        && !ev.mods.cmd
        && s.model.sidebar.edit.is_none()
        && let Some(id) = s.model.selection.selected()
    {
        s.sidebar_start_inline_rename(id, tx);
        return true;
    }
    if ev.key == Key::Escape
        && (s.model.sidebar.inline_rename.is_some()
            || s.model.sidebar.filter_open
            || s.model.sidebar.info_menu
            || s.model.sidebar.hover_card.is_some())
    {
        s.sidebar_dismiss_transient(tx);
        return true;
    }
    false
}

fn poll(s: &mut Desktop, clock: f64, tx: &mut Tx) -> bool {
    let pane_changed = sync_sidebar_pane(s, tx);
    let zoom = s.widgets.image_zoom.poll(clock, tx);
    let draft_marks_changed = s.refresh_draft_marks()
        || (!s
            .widgets
            .draft_outline
            .matches_theme(s.widgets.last_dark.get())
            && {
                s.update_draft_outline();
                true
            });
    let completion = if s.widgets.draft.focused
        || s.model.composer.completion.token.is_some()
        || s.model.composer.completion.due.is_some()
    {
        poll_completion(s, clock, tx)
    } else {
        false
    };
    let palette = poll_palette(s, clock, tx);
    let has_tool_timeout = s.model.transcript().acp_partial.iter().any(|item| {
        matches!(item, model::TimelineItem::Tool(tool) if tool.status == model::ToolBadge::Running
            && tool.record.started_at.is_some() && tool.timeout_ms.is_some())
    });
    let tick_ms: Option<i64> = if has_tool_timeout {
        Some(500)
    } else if s.model.busy() {
        Some(1_000)
    } else if s.model.cache().threads().next().is_some() {
        Some(60_000)
    } else {
        None
    };
    let tool_timer = if let Some(tick_ms) = tick_ms {
        let now = crate::model::time::now_ms();
        tx.wake_after(Duration::from_millis(
            u64::try_from(tick_ms).unwrap_or(1_000),
        ));
        if now.saturating_sub(s.model.disclosure.tool_clock) >= tick_ms {
            s.timeline_tick_tool_clock(now, tx);
            true
        } else {
            false
        }
    } else {
        false
    };
    s.expire_toasts(clock, tx)
        || pane_changed
        || zoom
        || draft_marks_changed
        || completion
        || palette
        || tool_timer
}

fn sync_sidebar_pane(s: &mut Desktop, tx: &mut Tx) -> bool {
    if s.widgets.sidebar_pane.is_resizing() {
        return false;
    }
    let open = s.widgets.sidebar_pane.is_open();
    let width = s.widgets.sidebar_pane.width();
    let changed =
        s.model.panels.sidebar.open != open || (s.model.panels.sidebar.width - width).abs() >= 0.5;
    if changed {
        s.sidebar_pane_changed(open, width, tx);
    }
    changed
}

/// Re-derives the completion token after caret moves that change no text
/// (arrow keys, clicks) and fires debounced file searches when due. Focus
/// changes arrive through the draft field's `on_focus_change` instead.
fn poll_completion(s: &mut Desktop, clock: f64, tx: &mut Tx) -> bool {
    let before_token = s.model.composer.completion.token.clone();
    let before_due = s.model.composer.completion.due;
    let cursor = s.draft_cursor();
    let token = (s.model.connected() && s.model.composer.open_picker.is_none())
        .then(|| {
            model::completion_token_at(
                &s.widgets.draft.text,
                &cursor,
                &s.widgets.draft_outline.pills,
            )
        })
        .flatten();
    if token == before_token && before_due.is_none_or(|due| clock < due) {
        return false;
    }
    s.composer_poll_completion(clock, &cursor, tx);
    s.model.composer.completion.token != before_token
        || s.model.composer.completion.due != before_due
}

fn poll_palette(s: &mut Desktop, clock: f64, tx: &mut Tx) -> bool {
    if !s.model.palette.pages.stack.is_empty() {
        if s.model.palette.pages.stack.last().is_some_and(|page| {
            use crate::model::projects::PagePhase;
            matches!(page.phase, PagePhase::Debouncing(due) if clock >= due)
        }) {
            s.palette_poll(clock, tx);
            return true;
        }
        return false;
    }
    if !s.model.palette.open
        || s.model.palette.filter.is_empty()
        || s.model.palette.filter.starts_with('>')
    {
        return false;
    }
    let should_step = if s.model.connected() {
        matches!(s.model.palette.search, PaletteSearch::Idle)
            || matches!(s.model.palette.search, PaletteSearch::Debouncing(due) if clock >= due)
    } else {
        !matches!(s.model.palette.search, PaletteSearch::Idle)
    };
    if should_step {
        s.palette_poll(clock, tx);
    }
    should_step
}

/// Opens the desktop app and runs it until its window closes.
///
/// `config` overrides the config file location. `args` are Rune's tooling
/// flags, such as `--snap out.png --scene <name>` for a headless render.
pub fn run(config: Option<&Path>, rune_args: Vec<String>) {
    let tooling = rune::tooling::Args::parse_from(rune_args.clone());
    let headless = tooling.headless();
    let preview = headless && tooling.scene.is_some();
    if !headless {
        rune::prewarm_gpu();
    }
    let scene_theme = preview
        .then(|| std::env::var("VIZ_SCENE_THEME").ok())
        .flatten();
    let (theme_error, endpoint) = if preview {
        let _ = theme::install(&DesktopConfig::default().theme, scene_theme.as_deref());
        (None, Err(String::new()))
    } else {
        match Component::Desktop.load_client::<DesktopConfig>(config) {
            Ok((client, config)) => {
                let endpoint = Endpoint::from_connection(&client.server).map_err(|e| e.to_string());
                (
                    theme::install(&config.theme, scene_theme.as_deref()),
                    endpoint,
                )
            }
            Err(error) => {
                let _ = theme::install(&DesktopConfig::default().theme, scene_theme.as_deref());
                let detail = error.to_string();
                (Some(detail.clone()), Err(detail))
            }
        }
    };
    rune::text::set_icon_swap(Some(ui::swap_kit_icon));
    let session_slot = Arc::new(OnceLock::new());
    let ui_slot = Arc::new(OnceLock::new());
    let session_slot_init = Arc::clone(&session_slot);
    let ui_slot_init = Arc::clone(&ui_slot);
    let app = App::new(AppSpec {
        min_size: Some((720.0, 480.0)),
        fonts: &[],
        families: theme::families(),
        scenes: scenes::SCENES,
        setup: Some(|s, waker| {
            s.widgets.images = Some(ImageCache::new(waker));
        }),
        on_key: Some(on_key),
        poll: (!preview).then_some(poll),
        ..AppSpec::new("viz", WINDOW_SIZE, Desktop::detached, view)
    })
    .args(rune_args)
    .chrome(Chrome {
        full_size_content: cfg!(target_os = "macos"),
        traffic_lights: cfg!(target_os = "macos").then_some((
            theme::SIDEBAR_INSET,
            (theme::TOOLBAR_HEIGHT - Chrome::TRAFFIC_LIGHT) / 2.0,
        )),
        ..Chrome::DEFAULT
    })
    .centered()
    .init(move || {
        let mut desktop = Desktop::new(session_slot_init, ui_slot_init);
        if !preview {
            desktop.restore_prefs();
        }
        desktop
    })
    .on_focus(Desktop::set_focus)
    .on_popup_menu(shell::open_popup_menu);
    let ui = app.handle();
    let _ = ui_slot.set(ui.clone());
    if let Some(detail) = theme_error {
        ui.update(move |s, tx| {
            s.show_toast(
                tx,
                "Invalid desktop configuration",
                Some(detail),
                ui::Tone::Warning,
            );
        });
    }
    if !preview {
        platform::install_notifications(ui.clone());
        let (session, connected) = SessionHandle::spawn(
            endpoint,
            ClientInfo {
                kind: ClientKind::App,
                name: "desktop".into(),
            },
            move |event| {
                ui.update(move |s, tx| s.on_session_event(event, tx));
            },
        );
        let _ = session_slot.set(session);
        if headless {
            _ = connected.recv_timeout(HEADLESS_CONNECT_WAIT);
        }
    }
    app.run();
}
