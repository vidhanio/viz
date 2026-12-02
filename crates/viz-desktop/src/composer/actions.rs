//! Composer primary circular CTA buttons (Send, Stop, Steer,
//! Opening/Waiting spinner) and semantic `Mark::Pill` color palette.

use rune::{Color, El, PillStyle, el, icon, row};

use crate::{
    app::Desktop,
    model::chord::Chord,
    motion,
    theme::{HAIRLINE, ICON_MD, RADIUS_PILL, S2, S6, S32, Size, Theme},
    ui,
};

/// Diameter of the primary circular CTA button (`32×32pt`).
const PRIMARY_CIRCLE: f32 = S32;
/// Side length of the rounded square stop glyph (`11×11pt`).
const STOP_GLYPH: f32 = 11.0;

/// Renders the composer footer's right-most primary action cluster.
pub(super) fn primary_actions(s: &Desktop, t: &Theme) -> El {
    let m = &s.model;
    let actions = row()
        .key("composer-actions")
        .gap(S6)
        .center_y()
        .instant_changes();

    let sending_draft = m.launch_sending();
    let reading_attachments = m
        .attachment_target()
        .is_some_and(|target| m.connection.live.attachment_reads.contains(&target));
    if sending_draft || reading_attachments {
        let tip = if sending_draft {
            "Opening session…"
        } else {
            "Waiting for attachments…"
        };
        let held = row()
            .key("send")
            .role("button")
            .label(tip)
            .help(tip)
            .size(PRIMARY_CIRCLE, PRIMARY_CIRCLE)
            .center()
            .radius(RADIUS_PILL)
            .fill(t.text.alpha(0.12))
            .disabled(true)
            .child(ui::radar(ICON_MD, t.muted, t));
        return actions.child(held);
    }

    if m.busy() {
        return busy_actions(actions, s, t);
    }

    let enabled = m.can_send(&s.widgets.draft.text);
    let (fill, ink) = if enabled {
        (t.accent, t.on_accent)
    } else {
        (t.text.alpha(0.12), t.faint)
    };
    let mut send = circle_action(
        "send",
        "Send",
        "Send (Enter)",
        &ui::ARROW_UP,
        fill,
        ink,
        enabled,
        t,
    );
    if enabled {
        send = send.on_press_tx(|s: &mut Desktop, tx| {
            s.composer_send_input(tx);
        });
    }
    actions.child(send)
}

fn busy_actions(actions: El, s: &Desktop, t: &Theme) -> El {
    let m = &s.model;
    if !m.can_send(&s.widgets.draft.text) {
        let stop = row()
            .key("send")
            .role("button")
            .label("Stop generating")
            .help("Stop generating (Esc)")
            .shortcut_hint("Esc")
            .size(PRIMARY_CIRCLE, PRIMARY_CIRCLE)
            .center()
            .radius(RADIUS_PILL)
            .fill(t.danger.alpha(0.92))
            .hover(t.danger)
            .disabled(!m.connected())
            .focusable(m.connected())
            .focus_ring(HAIRLINE, S2, t.accent)
            .press_scale(motion::PRESS_SCALE)
            .on_press_tx(|s: &mut Desktop, tx| {
                s.composer_abort_at(tx.clock(), tx);
            })
            .child(
                el().size(STOP_GLYPH, STOP_GLYPH)
                    .radius(2.0)
                    .fill(t.on_danger)
                    .a11y_hidden(),
            );
        return actions.child(stop);
    }

    let stop_btn = row()
        .key("stop")
        .role("button")
        .label("Stop generating")
        .help(format!("Stop generating  {}", Chord::Stop.label()))
        .size(Size::Compact.height(), Size::Compact.height())
        .center()
        .radius(RADIUS_PILL)
        .fill(t.text.alpha(0.10))
        .hover(t.hover_wash)
        .disabled(!m.connected())
        .focusable(m.connected())
        .focus_ring(HAIRLINE, -HAIRLINE, t.accent)
        .press_scale(motion::PRESS_SCALE)
        .on_press_tx(|s: &mut Desktop, tx| {
            s.composer_abort_at(tx.clock(), tx);
        })
        .child(el().size(9.0, 9.0).radius(2.0).fill(t.danger).a11y_hidden());

    let steer = circle_action(
        "send",
        "Steer active turn",
        "Steer active turn (Enter)",
        &ui::CORNER_UP_RIGHT,
        t.steer,
        t.on_steer,
        true,
        t,
    )
    .on_press_tx(|s: &mut Desktop, tx| {
        s.composer_send_input(tx);
    });

    actions.child(stop_btn).child(steer)
}

#[expect(
    clippy::too_many_arguments,
    reason = "shared circular CTA builder accepts explicit tooltip, icon, and palette"
)]
fn circle_action(
    key: &'static str,
    label: &'static str,
    tooltip: &str,
    glyph: &'static rune::Icon,
    fill: Color,
    ink: Color,
    enabled: bool,
    t: &Theme,
) -> El {
    let mut button = row()
        .key(key)
        .role("button")
        .label(label)
        .help(tooltip)
        .size(PRIMARY_CIRCLE, PRIMARY_CIRCLE)
        .center()
        .radius(RADIUS_PILL)
        .fill(fill)
        .disabled(!enabled)
        .focusable(enabled)
        .focus_ring(HAIRLINE, S2, t.accent)
        .child(icon(glyph, ICON_MD + 1.0).color(ink).a11y_hidden());
    if enabled {
        button = button.hover_group().press_scale(motion::PRESS_SCALE);
    }
    button
}

/// Captures resolved pill inks so the `pill_style` closure stays `'static`
/// and zero-alloc.
#[derive(Clone, Copy)]
pub(super) struct PillPalette(ui::EntityPalette);

impl PillPalette {
    /// Resolves the shared [`ui::EntityPalette`] from the active [`Theme`].
    pub(super) fn from_theme(t: &Theme) -> Self {
        Self(ui::EntityPalette::from_theme(t))
    }

    /// Styles the typed target carried by the editor mark.
    pub(super) fn style(&self, mark: &str) -> PillStyle {
        use viz_client::protocol::PromptRef;

        let p = &self.0;
        let tinted = |kind| {
            let ink = p.ink(kind);
            PillStyle::default().bg(ink.rest).fg(ink.fg)
        };
        let style = PillStyle::default()
            .bg(p.ink(ui::EntityKind::Neutral).rest)
            .fg(p.text);
        match viz_client::core::PillRef::from_mark(mark).map(|mark| mark.target) {
            Some(PromptRef::File {
                path,
                directory: false,
            }) => style.icon(ui::file_icon(&path)),
            Some(PromptRef::File {
                directory: true, ..
            }) => style.icon(&ui::FOLDER),
            Some(PromptRef::Thread { .. }) => tinted(ui::EntityKind::Thread).icon(&ui::THREAD),
            Some(PromptRef::Task { .. }) => tinted(ui::EntityKind::Delegated).icon(&ui::BOT),
            Some(PromptRef::Environment { .. }) => style.icon(&ui::SERVER),
            Some(PromptRef::Model { harness, .. }) => {
                let glyph = harness.as_deref().map_or(&ui::CPU, ui::harness_icon);
                tinted(ui::EntityKind::Delegated).icon(glyph)
            }
            Some(PromptRef::Skill { .. }) => style.fg(p.steer).icon(&ui::SPARKLES),
            Some(PromptRef::Attachment { name, .. }) => style.icon(ui::file_icon(&name)),
            _ => style.fg(p.text_secondary),
        }
    }
}
