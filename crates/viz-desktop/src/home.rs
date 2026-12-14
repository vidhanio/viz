//! Centered new-thread Home / Draft Hero screen:
//!
//! - **State A (No project)**: `"What should we work on?"` + quiet `"No
//!   project"` trigger opening a flat `288px` searchable Project Picker
//!   combobox (`home/project_picker.rs`).
//! - **State B (Project selected)**: `"What should we build in <project>?"`
//!   (wide single line, stacked narrow fallback) + `"or start without a
//!   project"` sub-row ([`Bind::NewThreadWithoutProject`]).
//! - **State C (Zero projects configured)**: `"What should we work on?"`, `"Add
//!   a project, or start without one."`, primary `"Add project"` + outline
//!   `"Start without a project"`.
//! - **Bottom Context Strip**: Environment, Git worktree mode, and
//!   Branch/Base-ref selectors directly beneath the composer card.

mod project_picker;

use rune::{Align, Color, El, TextStyle, Transition, col, el, row, text};
use rune_kit_core::ButtonVariant;
use viz_client::protocol::Project;

use crate::{
    app::Desktop,
    composer,
    keymap::Bind,
    motion,
    state::Model,
    theme::{
        CHAT_CONTENT_MAX_WIDTH, CHAT_LANE_PADDING_X, HAIRLINE, ICON_MD, RADIUS_SM, S2, S4, S6, S8,
        S10, S16, S20, S24, Size, Theme,
    },
    ui,
};

/// Element key for the hero project selector trigger.
pub const PROJECT_TRIGGER_KEY: &str = "draft-project-trigger";
/// Short-viewport height threshold (`34rem` = `544pt`) switching hero layout
/// from vertical center to bottom-aligned dock.
const SHORT_VIEWPORT_HEIGHT: f32 = 544.0;
/// Narrow main-pane width threshold (`640pt`) switching headline scale.
const NARROW_WIDTH: f32 = 640.0;

/// Whether the main pane should render the centered Home / Draft Hero screen.
#[must_use]
pub const fn is_active(model: &Model) -> bool {
    model.connected() && model.selection.selected().is_none()
}

/// Renders the centered Home / Draft Hero surface and mounts its project
/// picker / context strip overlays into `layer`.
pub fn view(desktop: &Desktop, window: [f32; 2], theme: &Theme, layer: &mut Vec<El>) -> El {
    let model = &desktop.model;
    if model.selection.new_thread().is_none() && !model.core.workspace().has_projects() {
        return zero_projects_hero(theme);
    }

    let sidebar_w = desktop.widgets.sidebar_pane.shown_width();
    let main_width = (window[0] - sidebar_w).max(320.0);
    let lane_width = CHAT_LANE_PADDING_X
        .mul_add(-2.0, main_width)
        .clamp(240.0, CHAT_CONTENT_MAX_WIDTH);
    let narrow = main_width < NARROW_WIDTH;
    let short_viewport = window[1] <= SHORT_VIEWPORT_HEIGHT;

    let hero_exit = Transition::offset(0.0, -motion::TRAVEL_SMALL)
        .combined(Transition::opacity())
        .springs(motion::TITLE_PAIR);

    let hero = match model.project() {
        Some(project) => state_b_hero(desktop, project, lane_width, narrow, theme, layer),
        None => state_a_hero(desktop, narrow, theme, layer),
    }
    .key("home-hero-heading")
    .transition(hero_exit);

    let dock = composer::home_composer(desktop, lane_width, window, theme, layer);

    let content = col()
        .key("home-column")
        .w_full()
        .max_w(CHAT_CONTENT_MAX_WIDTH)
        .items_center()
        .child_exit(hero_exit)
        .child(hero)
        .child(dock);

    let screen = if short_viewport {
        col()
            .key("home-screen")
            .w_full()
            .h_full()
            .min_h(0.0)
            .px(CHAT_LANE_PADDING_X)
            .pb(S16)
            .items_center()
            .justify_end()
            .child(content)
    } else {
        col()
            .key("home-screen")
            .w_full()
            .h_full()
            .min_h(0.0)
            .px(CHAT_LANE_PADDING_X)
            .items_center()
            .child(el().grow(1.0).a11y_hidden())
            .child(content)
            .child(el().grow(1.08).a11y_hidden())
    };
    screen.transition(hero_exit)
}

/// State A: No project selected (`"What should we work on?"` + `"No project"`).
fn state_a_hero(desktop: &Desktop, narrow: bool, theme: &Theme, layer: &mut Vec<El>) -> El {
    let open = is_project_picker_open(desktop);
    let headline_font = if narrow {
        theme.hero_narrow
    } else {
        theme.hero
    };

    let trigger = row()
        .key(PROJECT_TRIGGER_KEY)
        .role("combobox")
        .label("Project: No project")
        .expanded(open)
        .focusable(true)
        .focus_ring(HAIRLINE, S2, theme.accent)
        .hover_group()
        .radius(RADIUS_SM)
        .px(S4)
        .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
            desktop.toggle_home_project_picker(tx);
        })
        .child(
            col()
                .items_center()
                .gap(S2)
                .a11y_hidden()
                .child(
                    text("No project")
                        .font(theme.ui)
                        .color(if open { theme.text } else { theme.muted })
                        .group_color(theme.text),
                )
                .child(hover_underline(open, theme.text, theme.muted)),
        );

    if open {
        project_picker::popover(desktop, theme, layer);
    }

    col()
        .w_full()
        .items_center()
        .pb(S16)
        .child(
            text("What should we work on?")
                .font(headline_font)
                .color(theme.text_strong)
                .align(Align::Center),
        )
        .child(row().mt(S8).h(S24).center().child(trigger))
}

/// State B: Project selected (`"What should we build in <project>?"` +
/// `"or start without a project"`).
#[expect(
    clippy::too_many_arguments,
    reason = "the home hero composes its project, session, and start controls as one panel"
)]
fn state_b_hero(
    desktop: &Desktop,
    project: &Project,
    lane_width: f32,
    narrow: bool,
    theme: &Theme,
    layer: &mut Vec<El>,
) -> El {
    let open = is_project_picker_open(desktop);
    let approx_chars = "What should we build in ?".len() + project.name.chars().count();
    #[expect(
        clippy::cast_precision_loss,
        reason = "project title length is small and used only for single-line fit estimate"
    )]
    let estimated_w = (approx_chars as f32).mul_add(15.8, 44.0);
    let inline_fit = !narrow && estimated_w <= lane_width - 16.0;

    let heading = if inline_fit {
        state_b_inline_heading(project, open, theme)
    } else {
        state_b_stacked_heading(project, lane_width, narrow, open, theme)
    };

    if open {
        project_picker::popover(desktop, theme, layer);
    }

    let without_shortcut = Bind::NewThreadWithoutProject.label();
    let without = row()
        .key("start-without-project")
        .role("button")
        .label("or start without a project")
        .help(format!("Start without a project ({without_shortcut})"))
        .shortcut_hint(&without_shortcut)
        .focusable(true)
        .focus_ring(HAIRLINE, S2, theme.accent)
        .hover_group()
        .radius(RADIUS_SM)
        .px(S4)
        .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
            desktop.start_without_project(tx);
        })
        .child(
            col()
                .items_center()
                .gap(S2)
                .a11y_hidden()
                .child(
                    text("or start without a project")
                        .font(theme.ui)
                        .color(theme.faint)
                        .group_color(theme.muted),
                )
                .child(hover_underline(false, theme.muted, theme.muted)),
        );

    col()
        .w_full()
        .items_center()
        .pb(S16)
        .child(heading)
        .child(row().mt(S8).h(S24).center().child(without))
}

fn state_b_inline_heading(project: &Project, open: bool, theme: &Theme) -> El {
    let project_font = TextStyle {
        weight: 520.0,
        ..theme.hero
    };
    let trigger = row()
        .key(PROJECT_TRIGGER_KEY)
        .role("combobox")
        .label(format!("Project: {}", project.name))
        .expanded(open)
        .focusable(true)
        .focus_ring(HAIRLINE, S2, theme.accent)
        .hover_group()
        .radius(RADIUS_SM)
        .px(S4)
        .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
            desktop.toggle_home_project_picker(tx);
        })
        .child(
            col()
                .items_center()
                .gap(S2)
                .a11y_hidden()
                .child(
                    row()
                        .center_y()
                        .gap(S8)
                        .child(ui::project_mark(Some(project), 22.0, theme))
                        .child(
                            text(&project.name)
                                .font(project_font)
                                .color(theme.text_strong),
                        ),
                )
                .child(hover_underline(open, theme.text_strong, theme.muted)),
        );
    row()
        .w_full()
        .center()
        .child(
            text("What should we build in ")
                .font(theme.hero)
                .color(theme.text_strong),
        )
        .child(trigger)
        .child(text("?").font(theme.hero).color(theme.text_strong))
}

#[expect(
    clippy::fn_params_excessive_bools,
    clippy::too_many_lines,
    reason = "the stacked home heading composes its project name, path, and branch state"
)]
fn state_b_stacked_heading(
    project: &Project,
    lane_width: f32,
    narrow: bool,
    open: bool,
    theme: &Theme,
) -> El {
    let headline_font = if narrow {
        theme.hero_narrow
    } else {
        theme.hero
    };
    let trigger_font = TextStyle {
        size: 16.0,
        line_height: 22.0,
        weight: 520.0,
        ..theme.ui_medium
    };
    let trigger = row()
        .key(PROJECT_TRIGGER_KEY)
        .role("combobox")
        .label(format!("Project: {}", project.name))
        .expanded(open)
        .focusable(true)
        .focus_ring(HAIRLINE, S2, theme.accent)
        .hover_group()
        .radius(RADIUS_SM)
        .px(S6)
        .py(S2)
        .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
            desktop.toggle_home_project_picker(tx);
        })
        .child(
            col()
                .items_center()
                .gap(S2)
                .a11y_hidden()
                .child(
                    row()
                        .center_y()
                        .gap(S6)
                        .child(ui::project_mark(Some(project), 16.0, theme))
                        .child(
                            text(&project.name)
                                .font(trigger_font)
                                .color(theme.text_strong)
                                .max_w(lane_width - 64.0)
                                .truncate(),
                        )
                        .child(
                            motion::chevron(&ui::CHEVRON_OPEN, ICON_MD, open, std::f32::consts::PI)
                                .color(theme.muted)
                                .group_color(theme.text),
                        ),
                )
                .child(hover_underline(open, theme.text, theme.muted)),
        );
    col()
        .w_full()
        .items_center()
        .gap(S4)
        .child(
            text("What should we build?")
                .font(headline_font)
                .color(theme.text_strong)
                .align(Align::Center),
        )
        .child(trigger)
}

/// State C: Zero projects configured on first launch.
fn zero_projects_hero(theme: &Theme) -> El {
    let add = rune_kit_core::Button::new("Add project")
        .variant(ButtonVariant::Submit)
        .control_size(Size::Default.kit())
        .icon(&ui::PLUS)
        .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
            desktop.project_pick_folder(tx);
        })
        .build(&theme.kit)
        .key("hero-add-project");

    let without = rune_kit_core::Button::new("Start without a project")
        .variant(ButtonVariant::Neutral)
        .control_size(Size::Default.kit())
        .icon(&ui::MESSAGE_SQUARE_DASHED)
        .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
            desktop.sidebar_new_thread_in(None, None, tx);
        })
        .build(&theme.kit)
        .key("hero-without-project");

    col()
        .key("home-zero-projects")
        .w_full()
        .h_full()
        .min_h(0.0)
        .px(CHAT_LANE_PADDING_X)
        .center()
        .child(
            col()
                .w_full()
                .max_w(420.0)
                .items_center()
                .child(
                    text("What should we work on?")
                        .font(theme.hero)
                        .color(theme.text_strong)
                        .align(Align::Center),
                )
                .child(
                    text("Add a project, or start without one.")
                        .font(theme.ui)
                        .color(theme.muted)
                        .align(Align::Center)
                        .mt(S8),
                )
                .child(row().mt(S20).gap(S10).center().child(add).child(without)),
        )
}

fn hover_underline(always_visible: bool, open_color: Color, hover_color: Color) -> El {
    let bar = el()
        .w_full()
        .h(HAIRLINE)
        .fill(if always_visible {
            open_color
        } else {
            hover_color
        })
        .a11y_hidden();
    if always_visible {
        bar
    } else {
        bar.group_opacity(0.0, 1.0)
    }
}

fn is_project_picker_open(desktop: &Desktop) -> bool {
    let sending = desktop.model.launch_sending();
    desktop.model.composer.open_picker == Some(crate::state::Picker::HomeProject) && !sending
}
