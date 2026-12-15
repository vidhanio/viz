//! viz desktop app: threads in a sidebar, the selected one's timeline,
//! and a composer, in viz's own theme (`theme`) through `rune-kit-core`. `viz
//! desktop` opens the window; `viz desktop --snap out.png --scene <name>`
//! renders a scene headless.
//!
//! Architecture: `Desktop` holds client replica + transient UI state
//! (`state/`) and Rune widget controllers, talking directly to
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

#![expect(
    clippy::multiple_inherent_impl,
    reason = "`Desktop` controllers and `Model` views are implemented feature by feature across the module tree"
)]

mod app;
mod attachments;
mod composer;
mod git;
mod header;
mod home;
mod inspector;
mod keymap;
mod model_picker;
mod motion;

mod palette;
mod pills;
mod platform;
mod prefs;
mod projects;
mod requests;
#[cfg(debug_assertions)]
mod scenes;
mod shell;
mod sidebar;
mod state;
mod theme;

mod timeline;
mod ui;

use std::{
    path::{Path, PathBuf},
    time::Duration,
};

use keymap::Bind;
use rune::{App, AppSpec, Chrome, Cx, El, ImageCache, Key, KeyEvent, Tx, col};
#[cfg(debug_assertions)]
pub use scenes::{SceneSummary, scene_summaries};
use viz_client::SessionHandle;
use viz_config::{Component, theme::ThemeConfig};

use crate::{
    app::Desktop,
    shell::ShellSlots,
    state::{PaletteSearch, WINDOW_SIZE},
    theme::Theme,
};

/// Longest a headless run waits for the first connection attempt before
/// rendering.
const HEADLESS_CONNECT_WAIT: Duration = Duration::from_secs(5);

fn view(desktop: &Desktop, cx: &mut Cx<Desktop>) -> El {
    let reduced = cx.is_reduced_motion();
    let theme = Theme::get(cx.system_dark());
    let (window_width, window_height) = cx.window_size();
    let window = [window_width, window_height];
    desktop.widgets.last_dark.set(theme.kit.dark);
    cx.help_look(theme.help_look());
    let mut overlays = Vec::new();
    let (main, inspector) = if home::is_active(&desktop.model) {
        (
            col()
                .key("main")
                .w_full()
                .h_full()
                .min_h(0.0)
                .child(home::view(desktop, window, theme, &mut overlays)),
            None,
        )
    } else {
        let conversation = col()
            .key("main")
            .w_full()
            .h_full()
            .min_h(0.0)
            .child(timeline::timeline(desktop, theme, &mut overlays))
            .children(composer::composer(desktop, window, theme, &mut overlays));
        let inspector = inspector::pane(desktop, theme, &mut overlays);
        (conversation, inspector)
    };
    let sidebar = sidebar::sidebar(
        desktop,
        cx.titlebar_inset(),
        window_width,
        theme,
        &mut overlays,
    );
    let toolbar = header::toolbar(desktop, theme, &mut overlays);
    sidebar::overlays(desktop, window_width, theme, &mut overlays);
    palette::mount(desktop, theme, &mut overlays);
    composer::attachments::lightbox(desktop, window, reduced, theme, &mut overlays);
    timeline::file_preview::modal(desktop, window, reduced, theme, &mut overlays);
    let slots = ShellSlots {
        sidebar,
        toolbar,
        main,
        inspector,
        overlays,
    };
    shell::build(desktop, slots, cx.titlebar_inset(), reduced, theme)
}

#[expect(
    clippy::too_many_lines,
    reason = "one keyboard dispatch keeps global shortcuts and focused-widget routing ordered"
)]
fn on_key(desktop: &mut Desktop, ev: &KeyEvent, tx: &mut Tx) -> bool {
    if Bind::Palette.matches(ev, tx) {
        desktop.palette_toggle(tx);
        return true;
    }
    if desktop.model.palette.open {
        return false;
    }
    if Bind::ModelPicker.matches(ev, tx) && state::picker_scope(&desktop.model).is_some() {
        desktop.model_picker_toggle(Some(tx));
        return true;
    }
    if desktop.shortcuts_blocked() {
        return false;
    }
    if Bind::HomeProjectPicker.matches(ev, tx) && home::is_active(&desktop.model) {
        desktop.toggle_home_project_picker(tx);
        return true;
    }
    if Bind::NewThreadWithoutProject.matches(ev, tx) && desktop.model.connected() {
        desktop.start_without_project(tx);
        return true;
    }
    if Bind::Inspector.matches(ev, tx) && desktop.model.selection.selected().is_some() {
        desktop.inspector_toggle_pane(tx);
        return true;
    }
    // A text selection in the draft keeps mod+b for bold.
    if Bind::Sidebar.matches(ev, tx)
        && !(desktop.widgets.draft.focused
            && desktop.widgets.draft.anchor != desktop.widgets.draft.focus)
    {
        desktop.sidebar_toggle_pane(tx);
        return true;
    }
    if Bind::Back.matches(ev, tx) {
        desktop.go_back(tx);
        return true;
    }
    if Bind::Forward.matches(ev, tx) {
        desktop.go_forward(tx);
        return true;
    }
    if Bind::NewThread.matches(ev, tx) {
        desktop.sidebar_new_thread(tx);
        return true;
    }
    if Bind::Stop.matches(ev, tx) && desktop.model.busy() {
        desktop.composer_abort(tx);
        return true;
    }
    if let Some(index) = keymap::jump_digit(ev, tx) {
        desktop.sidebar_jump_to_index(index, tx);
        return true;
    }
    if Bind::Rename.matches(ev, tx)
        && desktop.model.sidebar.edit.is_none()
        && let Some(id) = desktop.model.selection.selected()
    {
        desktop.sidebar_start_inline_rename(id, tx);
        return true;
    }
    // Focused overlays (palette, pickers, completion) take Escape first;
    // what reaches here closes the topmost one left, and only that one.
    if ev.key == Key::Escape && !ev.mods.shift && !ev.mods.alt {
        return desktop.dismiss_top_overlay(tx);
    }
    false
}

fn poll(desktop: &mut Desktop, clock: f64, tx: &mut Tx) -> bool {
    let pane_changed = desktop.flush_pane_prefs(tx);
    let zoom = desktop.widgets.image_zoom.poll(clock, tx);
    let draft_marks_changed = desktop.refresh_draft_marks()
        || (!desktop
            .widgets
            .draft_outline
            .matches_theme(desktop.widgets.last_dark.get())
            && {
                desktop.update_draft_outline();
                true
            });
    let completion = if desktop.widgets.draft.focused
        || desktop.model.composer.completion.token.is_some()
        || desktop.model.composer.completion.due.is_some()
    {
        poll_completion(desktop, clock, tx)
    } else {
        false
    };
    let palette = poll_palette(desktop, clock, tx);
    let has_tool_timeout = desktop.model.transcript().into_iter().flat_map(|transcript| &transcript.acp_partial).any(|item| {
        matches!(item, state::TimelineItem::Tool(tool) if tool.status == state::ToolBadge::Running
            && tool.record.started_at.is_some() && tool.timeout_ms.is_some())
    });
    let tick_ms: Option<i64> = if has_tool_timeout {
        Some(500)
    } else if desktop.model.busy() {
        Some(1_000)
    } else if desktop.model.core.workspace().threads().next().is_some() {
        Some(60_000)
    } else {
        None
    };
    let tool_timer = if let Some(tick_ms) = tick_ms {
        let now = viz_client::time::now_ms();
        tx.wake_after(Duration::from_millis(
            u64::try_from(tick_ms).unwrap_or(1_000),
        ));
        if now.saturating_sub(desktop.model.disclosure.tool_clock) >= tick_ms {
            desktop.timeline_tick_tool_clock(now, tx);
            true
        } else {
            false
        }
    } else {
        false
    };
    desktop.expire_toasts(clock, tx)
        || pane_changed
        || zoom
        || draft_marks_changed
        || completion
        || palette
        || tool_timer
}

/// Re-derives the completion token after caret moves that change no text
/// (arrow keys, clicks) and fires debounced file searches when due. Focus
/// changes arrive through the draft field's `on_focus_change` instead.
fn poll_completion(desktop: &mut Desktop, clock: f64, tx: &mut Tx) -> bool {
    let before_token = desktop.model.composer.completion.token.clone();
    let before_due = desktop.model.composer.completion.due;
    let cursor = desktop.draft_cursor();
    let token = (desktop.model.connected() && desktop.model.composer.open_picker.is_none())
        .then(|| {
            state::completion_token_at(
                &desktop.widgets.draft.text,
                &cursor,
                &desktop.widgets.draft_outline.pills,
            )
        })
        .flatten();
    if token == before_token && before_due.is_none_or(|due| clock < due) {
        return false;
    }
    desktop.composer_poll_completion(clock, &cursor, tx);
    desktop.model.composer.completion.token != before_token
        || desktop.model.composer.completion.due != before_due
}

fn poll_palette(desktop: &mut Desktop, clock: f64, tx: &mut Tx) -> bool {
    if !desktop.model.palette.pages.stack.is_empty() {
        if desktop
            .model
            .palette
            .pages
            .stack
            .last()
            .is_some_and(|page| {
                use crate::state::projects::PagePhase;
                matches!(page.phase, PagePhase::Debouncing(due) if clock >= due)
            })
        {
            desktop.palette_poll(clock, tx);
            return true;
        }
        return false;
    }
    if !desktop.model.palette.open
        || desktop.model.palette.filter.is_empty()
        || desktop.model.palette.filter.starts_with('>')
    {
        return false;
    }
    let should_step = if desktop.model.connected() {
        matches!(desktop.model.palette.search, PaletteSearch::Idle)
            || matches!(desktop.model.palette.search, PaletteSearch::Debouncing(due) if clock >= due)
    } else {
        !matches!(desktop.model.palette.search, PaletteSearch::Idle)
    };
    if should_step {
        desktop.palette_poll(clock, tx);
    }
    should_step
}

/// Opens the desktop app and runs it until its window closes.
///
/// `config` overrides the config file location. `launch_dir` places threads
/// started without a project. `args` are Rune's tooling
/// flags, such as `--snap out.png --scene <name>` for a headless render.
#[expect(
    clippy::too_many_lines,
    reason = "application startup wires the session, model, and Rune runtime in one sequence"
)]
pub fn run(
    runtime: tokio::runtime::Runtime,
    config: Option<&Path>,
    launch_dir: PathBuf,
    rune_args: Vec<String>,
) {
    let tooling = rune::tooling::Args::parse_from(rune_args.clone());
    let headless = tooling.headless();
    let preview = headless && tooling.scene.is_some();
    if !headless {
        rune::prewarm_gpu();
    }
    let scene_theme = preview
        .then(|| std::env::var("VIZ_SCENE_THEME").ok())
        .flatten();
    let mut drafts = None;
    let mut prefs = None;
    let (theme_error, endpoint) = if preview {
        let _ = theme::install(&ThemeConfig::default(), scene_theme.as_deref());
        (None, Err(String::new()))
    } else {
        match Component::Client.load::<viz_config::Client>(config) {
            Ok(client) => {
                let endpoint = viz_config::StateRoot::load(config)
                    .map(|state| state.client())
                    .map_err(|error| error.to_string())
                    .and_then(|dir| {
                        prefs = Some(dir.join("desktop.json"));
                        drafts = Some(
                            runtime
                                .block_on(viz_client::draft::Store::open(&dir))
                                .map_err(|error| error.to_string())?,
                        );
                        client.endpoint(config).map_err(|error| error.to_string())
                    });
                (
                    theme::install(&client.theme, scene_theme.as_deref()),
                    endpoint,
                )
            }
            Err(error) => {
                let _ = theme::install(&ThemeConfig::default(), scene_theme.as_deref());
                let detail = viz_client::report(&error);
                (Some(detail.clone()), Err(detail))
            }
        }
    };
    rune::text::set_icon_swap(Some(ui::swap_kit_icon));
    let app = App::new(AppSpec {
        min_size: Some((720.0, 480.0)),
        fonts: &[],
        families: theme::families(),
        #[cfg(debug_assertions)]
        scenes: scenes::SCENES,
        setup: Some(|desktop: &mut Desktop, waker| {
            desktop.widgets.images = Some(ImageCache::new(waker));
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
    .centered();
    // The handle exists before the state it reaches, so the session's
    // events and the shell can both be wired up front.
    let ui = app.handle();
    if let Some(detail) = theme_error {
        ui.update(move |desktop, tx| {
            desktop.show_toast(
                tx,
                "Invalid desktop configuration",
                Some(detail),
                ui::Tone::Warning,
            );
        });
    }
    let session = if preview {
        SessionHandle::detached()
    } else {
        platform::install_notifications(ui.clone());
        let events = ui.clone();
        let (session, connected) = SessionHandle::spawn(runtime, endpoint, None, move |event| {
            events.update(move |desktop, tx| desktop.on_session_event(event, tx));
        });
        if headless {
            _ = connected.recv_timeout(HEADLESS_CONNECT_WAIT);
        }
        session
    };
    let app = app
        .init(move || {
            let mut desktop = Desktop::new(session, Some(ui));
            if let Some(store) = drafts {
                desktop.draft_tasks = viz_client::draft::DraftTasks::new(store);
            }
            desktop.model.launch_dir = launch_dir;
            if let Some(path) = prefs {
                desktop.restore_prefs(path);
            }
            desktop
        })
        .on_close_request(|desktop, tx| {
            desktop.request_quit(tx);
            rune::CloseResponse::Defer
        })
        .on_quit_request(|desktop, tx| {
            desktop.request_quit(tx);
            rune::QuitResponse::Defer
        })
        .on_focus(Desktop::set_focus)
        .on_popup_menu(shell::open_popup_menu);
    app.run();
}
