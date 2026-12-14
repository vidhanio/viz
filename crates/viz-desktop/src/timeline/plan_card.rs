//! Proposed Plan card: structured priority/status checklists and collapsible
//! (`416pt` max height with bottom fade) Markdown plans with overflow actions.

use rune::{El, Tx, col, el, icon, row, text};
use rune_kit_core::{IconButtonVariant, Markdown, Menu, MenuItem, Placement};
use viz_client::protocol::{PlanContent, PlanEntry, PlanPriority, PlanStatus};

use crate::{
    app::Desktop,
    motion,
    state::{PlanRow, TimelineItem, relative_path},
    theme::{CARD_INSET, HAIRLINE, ICON_MD, RADIUS_CARD, S4, S6, S8, Size, Theme},
    ui,
};

/// Auto-collapse ceiling for long Markdown plans (`max-h-[26rem]` = `416pt`).
const PLAN_COLLAPSE_HEIGHT: f32 = 416.0;
/// Bottom fade band height over clipped long Markdown plans (`40pt`).
const PLAN_FADE_HEIGHT: f32 = 40.0;
/// Line threshold above which a Markdown plan offers collapse/expand.
const PLAN_COLLAPSE_LINES: usize = 16;
/// Character threshold above which a Markdown plan offers collapse/expand.
const PLAN_COLLAPSE_CHARS: usize = 1_000;

/// Renders a checklist or proposed Markdown [`PlanRow`].
pub fn plan_card(desktop: &Desktop, plan: &PlanRow, theme: &Theme) -> El {
    let menu_el = plan_menu_trigger(desktop, plan, theme);

    let subtitle = plan_header_subtitle(desktop, plan, theme);
    let header = row()
        .key("header")
        .w_full()
        .px(CARD_INSET)
        .py(S8)
        .gap(S8)
        .center_y()
        .fill(theme.surface_recessed)
        .child(
            rune_kit_core::Badge::new("Plan")
                .variant(rune_kit_core::BadgeVariant::Accent)
                .build(&theme.kit)
                .key("plan-badge"),
        )
        .child(subtitle)
        .child(el().grow(1.0).min_w(0.0).a11y_hidden())
        .child(menu_el);

    let collapsible = matches!(
        &plan.content,
        PlanContent::Markdown { text: source, .. } if should_collapse_plan(source)
    );
    let body = match &plan.content {
        PlanContent::Items { entries: steps } => checklist_body(steps, theme),
        PlanContent::Markdown { text: source, .. } => {
            markdown_body(desktop, &plan.key, source, theme)
        }
        PlanContent::Removed => el(),
    };

    let border = if theme.kit.dark {
        theme.hairline
    } else {
        theme.border_control
    };
    let card = col()
        .key("card")
        .role("region")
        .label("Plan")
        .w_full()
        .radius(RADIUS_CARD)
        .fill(theme.surface)
        .border(HAIRLINE, border)
        .clip_rounded(RADIUS_CARD)
        .child(header)
        .child(ui::rule(theme))
        .child(body);
    let row_el = col().key(plan.key.clone()).w_full().py(S6).child(card);
    if collapsible {
        motion::fold_row(row_el)
    } else {
        row_el
    }
}

/// Mounts the selected plan's menu in the window overlay layer.
pub fn mount_menu(desktop: &Desktop, theme: &Theme, layer: &mut Vec<El>) {
    if let Some(key) = &desktop.model.timeline.open_plan_menu
        && let Some(transcript) = desktop.model.transcript()
        && let Some(TimelineItem::Plan(plan)) = transcript
            .items
            .iter()
            .chain(&transcript.acp_partial)
            .find(|item| item.key() == key)
    {
        let copy_text = serialize_plan(&plan.content);
        let copy_id = format!("copy-{}", plan.key);
        Menu::new(plan_menu_key(&plan.key))
            .placement(Placement::BottomEnd)
            .min_width(164.0)
            .open(true)
            .on_close(|desktop: &mut Desktop| desktop.timeline_close_plan_menu(None))
            .item(MenuItem::new("Copy plan").icon(&ui::COPY).on_select_tx(
                move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.timeline_close_plan_menu(Some(tx));
                    desktop.timeline_copy_with_feedback(copy_id.clone(), copy_text.clone(), tx);
                },
            ))
            .build_overlay(&theme.overlay, layer);
    }
}

fn plan_menu_key(plan_key: &str) -> String {
    format!("{plan_key}-plan-menu")
}

fn plan_menu_trigger(desktop: &Desktop, plan: &PlanRow, theme: &Theme) -> El {
    let menu_open = desktop.model.timeline.open_plan_menu.as_deref() == Some(plan.key.as_str());
    let toggle_key = plan.key.clone();
    rune_kit_core::IconButton::new(&ui::MORE)
        .help("Plan actions")
        .variant(IconButtonVariant::GhostMuted)
        .control_size(Size::Micro.kit())
        .on_press(move |desktop: &mut Desktop| {
            desktop.timeline_toggle_plan_menu(toggle_key.clone());
        })
        .build(&theme.kit)
        .key(format!("{}-trigger", plan_menu_key(&plan.key)))
        .expanded(menu_open)
}

fn plan_header_subtitle(desktop: &Desktop, plan: &PlanRow, theme: &Theme) -> El {
    match &plan.content {
        PlanContent::Items { entries: steps } => {
            let done = steps
                .iter()
                .filter(|step| step.status == PlanStatus::Completed)
                .count();
            let total = steps.len();
            #[expect(
                clippy::cast_precision_loss,
                reason = "plan step counts are tiny integers"
            )]
            let value = done as f64;
            row()
                .gap(S4)
                .center_y()
                .child(
                    motion::RollingCount::new(
                        format!("{}-done", plan.key),
                        format!("{done}/{total}"),
                        value,
                        theme.small_medium,
                        theme.text_secondary,
                    )
                    .build(&theme.kit),
                )
                .child(text("completed").font(theme.small).color(theme.muted))
        }
        PlanContent::Markdown { path, .. } => {
            let label = path
                .as_deref()
                .map_or("Proposed plan", |path| relative_path(&desktop.model, path));
            text(label)
                .font(if path.is_some() {
                    theme.mono_small
                } else {
                    theme.small_medium
                })
                .color(theme.text_secondary)
                .truncate()
                .shrink()
                .min_w(0.0)
        }
        PlanContent::Removed => text("Plan removed").font(theme.small).color(theme.muted),
    }
}

fn checklist_body(steps: &[PlanEntry], theme: &Theme) -> El {
    col()
        .key("steps")
        .role("list")
        .w_full()
        .padding(CARD_INSET)
        .gap(S6)
        .children(steps.iter().enumerate().map(|(index, step)| {
            let (mark, ink) = match step.status {
                PlanStatus::Completed => (
                    icon(&ui::CIRCLE_CHECK, ICON_MD).color(theme.success),
                    theme.muted,
                ),
                PlanStatus::InProgress => (ui::spinner(theme), theme.text),
                PlanStatus::Pending => (
                    icon(&ui::CIRCLE_DASHED, ICON_MD).color(theme.faint),
                    theme.text,
                ),
            };
            let mut step_row = row()
                .key(format!("step-{index}"))
                .role("listitem")
                .w_full()
                .gap(S8)
                .items_start()
                .child(ui::lead(mark, theme.ui.line_height))
                .child(
                    text(&step.content)
                        .font(theme.ui)
                        .color(ink)
                        .wrap()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                );
            if step.priority == PlanPriority::High && step.status != PlanStatus::Completed {
                step_row = step_row.child(
                    rune_kit_core::Badge::new("High")
                        .build(&theme.kit)
                        .key("priority"),
                );
            }
            step_row
        }))
}

#[expect(
    clippy::too_many_lines,
    reason = "the plan Markdown body composes its framed header, prose, and copy control"
)]
fn markdown_body(desktop: &Desktop, key: &str, source: &str, theme: &Theme) -> El {
    let collapsible = should_collapse_plan(source);
    let fold_key = format!("{key}-expanded");
    let expanded = !collapsible || desktop.model.is_fold_open(&fold_key, false);
    let cwd = desktop.model.thread_state().map(|st| st.cwd.as_str());
    let prepared = super::markdown::prepare_entity_markdown(source, &desktop.model);
    let md = super::markdown::with_entity_pills(
        Markdown::new(prepared.text.into_owned())
            .style(theme.markdown().body_font(theme.ui))
            .selectable(true)
            .copy_source(true),
        prepared.tooltips,
        cwd,
        theme,
    )
    .build(&theme.kit)
    .w_full();

    let mut content = col().w_full().padding(CARD_INSET).child(md);
    if collapsible && !expanded {
        content =
            content
                .max_h(PLAN_COLLAPSE_HEIGHT)
                .clip_fade_linear(0.0, 0.0, 0.0, PLAN_FADE_HEIGHT);
    }

    if !collapsible {
        return content;
    }

    let toggle_key = fold_key;
    let anchor_key = key.to_owned();
    let footer = row()
        .key("plan-toggle")
        .w_full()
        .px(CARD_INSET)
        .py(S6)
        .center()
        .child(
            rune_kit_core::Button::new(if expanded {
                "Collapse plan"
            } else {
                "Expand plan"
            })
            .variant(rune_kit_core::ButtonVariant::GhostMuted)
            .control_size(Size::Micro.kit())
            .icon(if expanded {
                &ui::CHEVRON_UP
            } else {
                &ui::CHEVRON_OPEN
            })
            .on_press(move |desktop: &mut Desktop, tx: &mut Tx| {
                desktop.timeline_toggle_fold(
                    &toggle_key,
                    false,
                    Some(anchor_key.clone()),
                    Some(tx),
                );
            })
            .build(&theme.kit)
            .key("toggle"),
        );

    col()
        .key("markdown-body")
        .w_full()
        .child(content)
        .child(ui::rule(theme))
        .child(footer)
}

fn should_collapse_plan(source: &str) -> bool {
    source.len() > PLAN_COLLAPSE_CHARS || source.lines().count() > PLAN_COLLAPSE_LINES
}

fn serialize_plan(content: &PlanContent) -> String {
    match content {
        PlanContent::Markdown { text, .. } => text.clone(),
        PlanContent::Items { entries: steps } => steps
            .iter()
            .map(|step| {
                let mark = match step.status {
                    PlanStatus::Completed => "x",
                    PlanStatus::InProgress => "-",
                    PlanStatus::Pending => " ",
                };
                format!("- [{mark}] {}", step.content)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        PlanContent::Removed => String::new(),
    }
}
