//! Composer primary circular CTA buttons (Send, Stop, Steer, Queue, Update,
//! Opening/Waiting spinner) and semantic `Mark::Pill` color palette.

use rune::{Color, El, PillStyle, el, icon, row};
use rune_kit::IconButtonVariant;

use crate::{
    app::Desktop,
    motion,
    theme::{HAIRLINE, ICON_MD, RADIUS_PILL, S2, S6, S32, Size, Theme},
    ui,
    update::{ComposerMsg, Msg},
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

    let sending_draft = m.selection.new_thread.as_ref().is_some_and(|d| d.sending);
    let reading_attachments = m
        .attachment_target()
        .is_some_and(|target| m.connection.live.attachment_reads.contains(&target))
        || m.composer.draft.has_pending_or_failed_attachments();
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

    if m.composer.editing_queued.is_some() {
        let enabled = m.can_send(&s.widgets.draft.text);
        let (fill, ink) = if enabled {
            (t.accent, t.on_accent)
        } else {
            (t.text.alpha(0.12), t.faint)
        };
        let mut update = circle_action(
            "send",
            "Update queued message",
            "Update queued message (Enter)",
            &ui::CHECK,
            fill,
            ink,
            enabled,
            t,
        );
        if enabled {
            update = update.on_press_tx(|s: &mut Desktop, tx| {
                s.dispatch(Msg::Composer(ComposerMsg::SendInput), tx);
            });
        }
        return actions.child(update);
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
            s.dispatch(Msg::Composer(ComposerMsg::SendInput), tx);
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
                s.dispatch(Msg::Composer(ComposerMsg::AbortAt(tx.clock())), tx);
            })
            .child(
                el().size(STOP_GLYPH, STOP_GLYPH)
                    .radius(2.0)
                    .fill(t.on_danger)
                    .a11y_hidden(),
            );
        return actions.child(stop);
    }

    let queue_hint = format!("Queue message ({}+Enter)", ui::COMMAND_KEY);
    let queue_btn = rune_kit::IconButton::new(&ui::LIST_PLUS)
        .help(&queue_hint)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(Size::Compact.kit())
        .disabled(!m.connected())
        .on_press_tx(|s: &mut Desktop, tx| {
            s.dispatch(Msg::Composer(ComposerMsg::QueueInput), tx);
        })
        .build(&t.k)
        .key("queue");

    let stop_btn = row()
        .key("stop")
        .role("button")
        .label("Stop generating")
        .help(format!("Stop generating  {}", ui::shortcut(".")))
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
            s.dispatch(Msg::Composer(ComposerMsg::AbortAt(tx.clock())), tx);
        })
        .child(el().size(9.0, 9.0).radius(2.0).fill(t.danger).a11y_hidden());

    let steer_tip = format!("Steer active turn · {}+Enter to queue", ui::COMMAND_KEY);
    let steer = circle_action(
        "send",
        "Steer active turn",
        &steer_tip,
        &ui::CORNER_UP_RIGHT,
        t.steer,
        t.on_accent,
        true,
        t,
    )
    .on_press_tx(|s: &mut Desktop, tx| {
        s.dispatch(Msg::Composer(ComposerMsg::SendInput), tx);
    });

    actions.child(stop_btn).child(queue_btn).child(steer)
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

/// Captures theme colors so the `pill_style` closure stays `'static` and
/// zero-alloc.
#[derive(Clone, Copy)]
pub(super) struct PillPalette {
    pill_bg: Color,
    accent_bg: Color,
    accent_text: Color,
    delegated_bg: Color,
    info_bg: Color,
    info: Color,
    steer: Color,
    text: Color,
    text_secondary: Color,
    delegated: Color,
    success: Color,
    muted: Color,
    danger: Color,
}

impl PillPalette {
    /// Extracts flat base16 pill tokens from the active [`Theme`].
    pub(super) fn from_theme(t: &Theme) -> Self {
        let tint = if t.k.dark { 0.14 } else { 0.10 };
        Self {
            pill_bg: t.text.alpha(if t.k.dark { 0.08 } else { 0.06 }),
            accent_bg: t.accent.alpha(tint),
            accent_text: t.accent_text,
            delegated_bg: t.delegated.alpha(tint),
            info_bg: t.info.alpha(tint),
            info: t.info,
            steer: t.steer,
            text: t.text,
            text_secondary: t.text_secondary,
            delegated: t.delegated,
            success: t.success,
            muted: t.muted,
            danger: t.danger,
        }
    }

    /// Styles the typed target carried by the editor mark.
    pub(super) fn style(&self, mark: &str) -> PillStyle {
        use viz_client::protocol::{GitHubItemKind, PromptRef};

        let style = PillStyle::default().bg(self.pill_bg).fg(self.text);
        match super::codec::PillRef::from_mark(mark).map(|mark| mark.target) {
            Some(PromptRef::File {
                path,
                directory: false,
            }) => style.icon(rune_kit::file_icon(&path)),
            Some(PromptRef::File {
                directory: true, ..
            }) => style.icon(&ui::FOLDER),
            Some(PromptRef::Thread { .. }) => style
                .bg(self.accent_bg)
                .fg(self.accent_text)
                .icon(&ui::THREAD),
            Some(PromptRef::Task { .. }) => style.bg(self.info_bg).fg(self.info).icon(&ui::BOT),
            Some(PromptRef::Environment { .. }) => style.icon(&ui::SERVER),
            Some(PromptRef::Model { harness, .. }) => {
                let glyph = harness.as_deref().map_or(&ui::CPU, ui::harness_icon);
                style.bg(self.delegated_bg).fg(self.delegated).icon(glyph)
            }
            Some(PromptRef::Skill { .. }) => style.fg(self.steer).icon(&ui::SPARKLES),
            Some(PromptRef::Attachment { name, .. }) => style.icon(rune_kit::file_icon(&name)),
            Some(PromptRef::GitHub { item }) => {
                let (fg, glyph) = match (item.kind, item.state.to_ascii_lowercase().as_str()) {
                    (GitHubItemKind::PullRequest, "merged") => (self.delegated, &ui::GIT_MERGE),
                    (GitHubItemKind::PullRequest, "draft") => (self.muted, &ui::PR_DRAFT),
                    (GitHubItemKind::PullRequest, "closed") => (self.danger, &ui::PR_CLOSED),
                    (GitHubItemKind::PullRequest, _) => (self.success, &ui::PR_OPEN),
                    (GitHubItemKind::Issue, "closed") => (self.delegated, &ui::CIRCLE_CHECK),
                    (GitHubItemKind::Issue, _) => (self.success, &ui::CIRCLE_DOT),
                };
                style.fg(fg).icon(glyph)
            }
            _ => style.fg(self.text_secondary),
        }
    }
}
