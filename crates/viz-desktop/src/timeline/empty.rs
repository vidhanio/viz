//! Empty, loading, and offline states shown when a timeline has no
//! conversation items yet.

use rune::{El, col, text};
use rune_kit::ButtonVariant;

use crate::{
    app::Desktop,
    motion,
    state::Status,
    theme::{EMPTY_TOP, EMPTY_WIDTH, S8, Size, Theme},
    ui,
};

/// A thread whose transcript hasn't arrived: nothing, then a quiet radar
/// spinner and caption if it takes a while.
pub fn loading(theme: &Theme) -> El {
    col()
        .key("loading")
        .w_full()
        .pt(EMPTY_TOP)
        .items_center()
        .gap(S8)
        .role("status")
        .label("Opening transcript")
        .child(ui::radar(crate::theme::ICON, theme.accent, theme))
        .child(
            text("Opening transcript…")
                .font(theme.small)
                .color(theme.faint),
        )
        .transition(motion::fade(motion::QUICK_PAIR))
        .enter_delay(motion::LOADING_DELAY)
}

/// What to show when the timeline has no messages (disconnected, connecting, or
/// an empty open thread).
#[expect(
    clippy::too_many_lines,
    reason = "the empty timeline composes its illustration, copy, and shortcut hints"
)]
pub fn empty_state(desktop: &Desktop, theme: &Theme) -> El {
    let model = &desktop.model;
    match &model.connection.status {
        Status::Error(message) | Status::Incompatible(message) => {
            let detail = if message.trim().is_empty() {
                "Start `viz server` to reconnect."
            } else {
                message.as_str()
            };
            let retry = rune_kit::Button::new("Retry")
                .variant(ButtonVariant::Neutral)
                .control_size(Size::Default.kit())
                .on_press_tx(|desktop: &mut Desktop, tx| {
                    desktop.reconnect(tx);
                })
                .build(&theme.kit)
                .key("retry");
            let mut body = col()
                .key("empty")
                .w_full()
                .max_w(EMPTY_WIDTH)
                .gap(S8)
                .items_center()
                .child(
                    text(
                        if matches!(model.connection.status, Status::Incompatible(_)) {
                            "Incompatible protocol"
                        } else {
                            "Offline"
                        },
                    )
                    .font(theme.title)
                    .color(theme.text),
                )
                .child(
                    text(detail)
                        .font(theme.ui)
                        .color(theme.muted)
                        .wrap_anywhere()
                        .max_lines(3)
                        .align(rune::Align::Center)
                        .w_full(),
                );
            if let Some(endpoint) = &model.connection.endpoint {
                body = body.child(
                    text(endpoint)
                        .font(theme.mono_small)
                        .color(theme.faint)
                        .truncate_middle()
                        .w_full()
                        .align(rune::Align::Center),
                );
            }
            return body.child(retry.mt(S8));
        }
        Status::Connecting => return ui::empty(None, "Connecting…", "", None, theme),
        Status::Connected { .. } => {}
    }
    let title = model
        .project()
        .map_or("New thread", |project| project.name.as_str());
    ui::empty(None, title, "", None, theme)
}
