//! Composer primary circular CTA buttons (Send, Stop, Steer,
//! Opening/Waiting spinner) and semantic `Mark::Pill` color palette.

use rune::{Color, El, PillStyle, el, icon, row};
use viz_client::pill::Pill;

use crate::{
    app::Desktop,
    keymap::Bind,
    motion,
    theme::{HAIRLINE, ICON_MD, RADIUS_PILL, S2, S6, S32, Size, Theme},
    ui,
};

/// Diameter of the primary circular CTA button (`32×32pt`).
const PRIMARY_CIRCLE: f32 = S32;
/// Side length of the rounded square stop glyph (`11×11pt`).
const STOP_GLYPH: f32 = 11.0;

/// Renders the composer footer's right-most primary action cluster.
pub(super) fn primary_actions(desktop: &Desktop, theme: &Theme) -> El {
    let model = &desktop.model;
    let actions = row()
        .key("composer-actions")
        .gap(S6)
        .center_y()
        .instant_changes();

    let sending_draft = model.launch_sending();
    let reading_attachments = model
        .attachment_target()
        .is_some_and(|target| model.connection.live.attachment_reads.contains(&target));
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
            .fill(theme.text.alpha(0.12))
            .disabled(true)
            .child(ui::radar(ICON_MD, theme.muted, theme));
        return actions.child(held);
    }

    if model.busy() {
        return busy_actions(actions, desktop, theme);
    }

    let enabled = model.can_send(&desktop.widgets.draft.text);
    let (fill, ink) = if enabled {
        (theme.accent, theme.on_accent)
    } else {
        (theme.text.alpha(0.12), theme.faint)
    };
    let mut send = circle_action(
        "send",
        "Send",
        if model.core.retry_launch() {
            viz_transcript::present::RETRY_LAUNCH
        } else {
            "Send (Enter)"
        },
        &ui::ARROW_UP,
        fill,
        ink,
        enabled,
        theme,
    );
    if enabled {
        send = send.on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
            desktop.composer_send_input(tx);
        });
    }
    actions.child(send)
}

#[expect(
    clippy::too_many_lines,
    reason = "the composer action bar reads as one control row"
)]
fn busy_actions(actions: El, desktop: &Desktop, theme: &Theme) -> El {
    let model = &desktop.model;
    if !model.can_send(&desktop.widgets.draft.text) {
        let stop = row()
            .key("send")
            .role("button")
            .label("Stop generating")
            .help("Stop generating (Esc)")
            .shortcut_hint("Esc")
            .size(PRIMARY_CIRCLE, PRIMARY_CIRCLE)
            .center()
            .radius(RADIUS_PILL)
            .fill(theme.danger.alpha(0.92))
            .hover(theme.danger)
            .disabled(!model.connected())
            .focusable(model.connected())
            .focus_ring(HAIRLINE, S2, theme.accent)
            .press_scale(motion::PRESS_SCALE)
            .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
                desktop.composer_abort(tx);
            })
            .child(
                el().size(STOP_GLYPH, STOP_GLYPH)
                    .radius(2.0)
                    .fill(theme.on_danger)
                    .a11y_hidden(),
            );
        return actions.child(stop);
    }

    let stop_btn = row()
        .key("stop")
        .role("button")
        .label("Stop generating")
        .help(format!("Stop generating  {}", Bind::Stop.label()))
        .size(Size::Compact.height(), Size::Compact.height())
        .center()
        .radius(RADIUS_PILL)
        .fill(theme.text.alpha(0.10))
        .hover(theme.hover_wash)
        .disabled(!model.connected())
        .focusable(model.connected())
        .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
        .press_scale(motion::PRESS_SCALE)
        .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
            desktop.composer_abort(tx);
        })
        .child(
            el().size(9.0, 9.0)
                .radius(2.0)
                .fill(theme.danger)
                .a11y_hidden(),
        );

    let steer = circle_action(
        "send",
        "Steer active turn",
        "Steer active turn (Enter)",
        &ui::CORNER_UP_RIGHT,
        theme.steer,
        theme.on_steer,
        true,
        theme,
    )
    .on_press(|desktop: &mut Desktop, tx: &mut rune::Tx| {
        desktop.composer_send_input(tx);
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
    theme: &Theme,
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
        .focus_ring(HAIRLINE, S2, theme.accent)
        .child(icon(glyph, ICON_MD + 1.0).color(ink).a11y_hidden());
    if enabled {
        button = button.hover_group().press_scale(motion::PRESS_SCALE);
    }
    button
}

/// Captures resolved pill inks so the `pill_style` closure stays `'static`.
#[derive(Clone, Copy)]
pub(super) struct PillPalette(ui::EntityPalette);

impl PillPalette {
    /// Resolves the shared [`ui::EntityPalette`] from the active [`Theme`].
    pub(super) fn from_theme(theme: &Theme) -> Self {
        Self(ui::EntityPalette::from_theme(theme))
    }

    /// Styles the typed target carried by the editor mark.
    pub(super) fn style(&self, mark: &str) -> PillStyle {
        viz_client::draft::PillRef::from_mark(mark).map_or_else(PillStyle::default, |mark| {
            crate::pills::editor_style(&Pill::of_ref(&mark.target), &self.0)
        })
    }
}
