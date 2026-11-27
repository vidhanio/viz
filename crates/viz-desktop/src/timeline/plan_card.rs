//! Proposed Plan card: structured priority/status checklists and collapsible
//! (`416pt` max height with bottom fade) Markdown plans with overflow actions.

use rune::{El, Tx, col, el, icon, row, text};
use rune_kit::{IconButtonVariant, Markdown, Menu, MenuItem, Placement};
use viz_client::protocol::{PlanContent, PlanEntry, PlanPriority, PlanStatus};

use crate::{
    app::Desktop,
    model::{PlanRow, TimelineItem, relative_path},
    motion,
    theme::{CARD_INSET, HAIRLINE, ICON_MD, RADIUS_CARD, S4, S6, S8, Size, Theme},
    ui,
    update::{Msg, TimelineMsg},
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
pub fn plan_card(s: &Desktop, plan: &PlanRow, t: &Theme) -> El {
    let menu_el = plan_menu_trigger(s, plan, t);

    let subtitle = plan_header_subtitle(s, plan, t);
    let header = row()
        .key("header")
        .w_full()
        .px(CARD_INSET)
        .py(S8)
        .gap(S8)
        .center_y()
        .fill(t.surface_recessed)
        .child(
            rune_kit::Badge::new("Plan")
                .variant(rune_kit::BadgeVariant::Accent)
                .build(&t.k)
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
        PlanContent::Items { entries: steps } => checklist_body(steps, t),
        PlanContent::Markdown { text: source, .. } => markdown_body(s, &plan.key, source, t),
    };

    let border = if t.k.dark {
        t.hairline
    } else {
        t.border_control
    };
    let card = col()
        .key("card")
        .role("region")
        .label("Plan")
        .w_full()
        .radius(RADIUS_CARD)
        .fill(t.surface)
        .border(HAIRLINE, border)
        .clip_rounded(RADIUS_CARD)
        .child(header)
        .child(ui::rule(t))
        .child(body);
    let row_el = col().key(plan.key.clone()).w_full().py(S6).child(card);
    if collapsible {
        motion::fold_row(row_el)
    } else {
        row_el
    }
}

/// Mounts the selected plan's menu in the window overlay layer.
pub fn mount_menu(s: &Desktop, t: &Theme, layer: &mut Vec<El>) {
    if let Some(key) = &s.model.timeline.open_plan_menu
        && let Some(TimelineItem::Plan(plan)) = s
            .model
            .transcript()
            .items
            .iter()
            .chain(&s.model.transcript().acp_partial)
            .find(|item| item.key() == key)
    {
        let copy_text = serialize_plan(&plan.content);
        let copy_id = format!("copy-{}", plan.key);
        let _ = Menu::new(plan_menu_key(&plan.key))
            .placement(Placement::BottomEnd)
            .min_width(164.0)
            .open(true)
            .on_close(|s: &mut Desktop| s.dispatch_local(Msg::Timeline(TimelineMsg::ClosePlanMenu)))
            .item(MenuItem::new("Copy plan").icon(&ui::COPY).on_select_tx(
                move |s: &mut Desktop, tx: &mut Tx| {
                    s.dispatch(Msg::Timeline(TimelineMsg::ClosePlanMenu), tx);
                    s.dispatch(
                        Msg::Timeline(TimelineMsg::CopyWithFeedback {
                            key: copy_id.clone(),
                            text: copy_text.clone(),
                        }),
                        tx,
                    );
                },
            ))
            .build(&t.overlay, layer);
    }
}

fn plan_menu_key(plan_key: &str) -> String {
    format!("{plan_key}-plan-menu")
}

fn plan_menu_trigger(s: &Desktop, plan: &PlanRow, t: &Theme) -> El {
    let menu_open = s.model.timeline.open_plan_menu.as_deref() == Some(plan.key.as_str());
    let toggle_key = plan.key.clone();
    rune_kit::IconButton::new(&ui::MORE)
        .help("Plan actions")
        .variant(IconButtonVariant::GhostMuted)
        .control_size(Size::Micro.kit())
        .on_press(move |s: &mut Desktop| {
            s.dispatch_local(Msg::Timeline(TimelineMsg::TogglePlanMenu(
                toggle_key.clone(),
            )));
        })
        .build(&t.k)
        .key(format!("{}-trigger", plan_menu_key(&plan.key)))
        .expanded(menu_open)
}

fn plan_header_subtitle(s: &Desktop, plan: &PlanRow, t: &Theme) -> El {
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
                .child(motion::rolling_count(
                    format!("{}-done", plan.key),
                    format!("{done}/{total}"),
                    value,
                    t.small_medium,
                    t.text_secondary,
                    false,
                    &t.k,
                ))
                .child(text("completed").font(t.small).color(t.muted))
        }
        PlanContent::Markdown { path, .. } => {
            let label = path.as_ref().map(|path| path.to_string_lossy());
            let label = label
                .as_deref()
                .map_or("Proposed plan", |p| relative_path(&s.model, p));
            text(label)
                .font(if path.is_some() {
                    t.mono_small
                } else {
                    t.small_medium
                })
                .color(t.text_secondary)
                .truncate()
                .shrink()
                .min_w(0.0)
        }
    }
}

fn checklist_body(steps: &[PlanEntry], t: &Theme) -> El {
    col()
        .key("steps")
        .role("list")
        .w_full()
        .padding(CARD_INSET)
        .gap(S6)
        .children(steps.iter().enumerate().map(|(index, step)| {
            let (mark, ink) = match step.status {
                PlanStatus::Completed => {
                    (icon(&ui::CIRCLE_CHECK, ICON_MD).color(t.success), t.muted)
                }
                PlanStatus::InProgress => (ui::spinner(t), t.text),
                PlanStatus::Pending => (icon(&ui::CIRCLE_DASHED, ICON_MD).color(t.faint), t.text),
            };
            let mut r = row()
                .key(format!("step-{index}"))
                .role("listitem")
                .w_full()
                .gap(S8)
                .items_start()
                .child(ui::lead(mark, t.ui.line_height))
                .child(
                    text(&step.content)
                        .font(t.ui)
                        .color(ink)
                        .wrap()
                        .grow(1.0)
                        .shrink()
                        .min_w(0.0),
                );
            if step.priority == PlanPriority::High && step.status != PlanStatus::Completed {
                r = r.child(rune_kit::Badge::new("High").build(&t.k).key("priority"));
            }
            r
        }))
}

fn markdown_body(s: &Desktop, key: &str, source: &str, t: &Theme) -> El {
    let collapsible = should_collapse_plan(source);
    let fold_key = format!("{key}-expanded");
    let expanded = !collapsible || s.model.is_fold_open(&fold_key, false);
    let cwd = s.model.thread_state().map(|st| st.cwd.as_str());
    let prepared = super::markdown::prepare_entity_markdown(source, &s.model);
    let md = super::markdown::with_entity_pills(
        Markdown::new(prepared.as_ref().to_owned())
            .style(t.markdown().body_font(t.ui))
            .selectable(true)
            .copy_source(true),
        &prepared,
        &s.model,
        cwd,
        t,
    )
    .build(&t.k)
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
            rune_kit::Button::new(if expanded {
                "Collapse plan"
            } else {
                "Expand plan"
            })
            .variant(rune_kit::ButtonVariant::GhostMuted)
            .control_size(crate::theme::Size::Micro.kit())
            .icon(if expanded {
                &ui::CHEVRON_UP
            } else {
                &ui::CHEVRON_OPEN
            })
            .on_press_tx(move |s: &mut Desktop, tx: &mut Tx| {
                s.dispatch(
                    Msg::Timeline(TimelineMsg::ToggleFold {
                        key: toggle_key.clone(),
                        default_open: false,
                        anchor: Some(anchor_key.clone()),
                    }),
                    tx,
                );
            })
            .build(&t.k)
            .key("toggle"),
        );

    col()
        .key("markdown-body")
        .w_full()
        .child(content)
        .child(ui::rule(t))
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
    }
}
