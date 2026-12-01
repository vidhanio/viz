//! Empty, loading, and offline states shown when a timeline has no
//! conversation items yet.

use rune::{El, col, text};
use rune_kit::ButtonVariant;

use crate::{
    app::Desktop,
    model::Status,
    motion,
    theme::{EMPTY_TOP, EMPTY_WIDTH, S8, Size, Theme},
    ui,
    update::{Msg, SelectionMsg},
};

/// A thread whose transcript hasn't arrived: nothing, then a quiet radar
/// spinner and caption if it takes a while.
pub fn loading(t: &Theme) -> El {
    col()
        .key("loading")
        .w_full()
        .pt(EMPTY_TOP)
        .items_center()
        .gap(S8)
        .role("status")
        .label("Opening transcript")
        .child(ui::radar(crate::theme::ICON, t.accent, t))
        .child(text("Opening transcript…").font(t.small).color(t.faint))
        .transition(motion::fade(motion::QUICK_PAIR))
        .enter_delay(motion::LOADING_DELAY)
}

/// What to show when the timeline has no messages (disconnected, connecting, or
/// an empty open thread).
pub fn empty_state(s: &Desktop, t: &Theme) -> El {
    let m = &s.model;
    match &m.connection.status {
        Status::Error(message) | Status::Incompatible(message) => {
            let detail = if message.trim().is_empty() {
                "Start `viz server` to reconnect."
            } else {
                message.as_str()
            };
            let retry = rune_kit::Button::new("Retry")
                .variant(ButtonVariant::Neutral)
                .control_size(Size::Default.kit())
                .on_press_tx(|s: &mut Desktop, tx| {
                    s.dispatch(Msg::Selection(SelectionMsg::Reconnect), tx);
                })
                .build(&t.k)
                .key("retry");
            let mut body = col()
                .key("empty")
                .w_full()
                .max_w(EMPTY_WIDTH)
                .gap(S8)
                .items_center()
                .child(
                    text(if matches!(m.connection.status, Status::Incompatible(_)) {
                        "Incompatible protocol"
                    } else {
                        "Offline"
                    })
                    .font(t.title)
                    .color(t.text),
                )
                .child(
                    text(detail)
                        .font(t.ui)
                        .color(t.muted)
                        .wrap_anywhere()
                        .max_lines(3)
                        .align(rune::Align::Center)
                        .w_full(),
                );
            if let Some(endpoint) = &m.connection.endpoint {
                body = body.child(
                    text(endpoint)
                        .font(t.mono_small)
                        .color(t.faint)
                        .truncate_middle()
                        .w_full()
                        .align(rune::Align::Center),
                );
            }
            return body.child(retry.mt(S8));
        }
        Status::Connecting => return ui::empty(None, "Connecting…", "", None, t),
        Status::Connected { .. } => {}
    }
    let title = m
        .project()
        .map_or("New thread", |project| project.name.as_str());
    ui::empty(None, title, "", None, t)
}
