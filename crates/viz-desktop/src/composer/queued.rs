//! Messages waiting for the running turn to stop, or held by an interrupt
//! until the next send, stacked right-aligned above the composer until their
//! runs start and they join the transcript.

use rune::{El, Tx, col, el, row, text};
use rune_kit::IconButtonVariant;
use viz_client::protocol::{CapacityWait, QueuedInputSummary, RemoveQueuedInput, RunId};

use crate::{
    app::Desktop,
    motion,
    state::submission::{PendingSubmission, SubmissionTarget},
    theme::{HAIRLINE, RADIUS_SURFACE, S2, S4, S8, S12, Size, Theme},
    ui,
};

/// Width fraction of a queued bubble, matching sent user bubbles.
const BUBBLE_FRAC: f32 = 0.80;
/// Lines of a queued message shown before it is clipped.
const PREVIEW_LINES: usize = 3;
/// Height at which the stack scrolls instead of pushing the timeline up.
const MAX_HEIGHT: f32 = 220.0;

/// The selected thread's queued messages, or `None` when nothing waits.
pub(super) fn stack(desktop: &Desktop, theme: &Theme) -> Option<El> {
    let state = desktop.model.thread_state()?;
    let queue = state.queue.as_slice();
    if queue.is_empty() {
        return None;
    }
    let held = state.held;
    let front = queue[0].run;
    let capacity = state.capacity.as_ref();
    let connected = desktop.model.connected();
    let items = col()
        .key("queued-list")
        .role("list")
        .label("Queued messages")
        .w_full()
        .gap(S8)
        .children(queue.iter().map(|input| {
            let waiting = capacity.filter(|_| input.run == front);
            card(input, held, waiting, connected, theme)
        }));
    Some(
        col()
            .key("queued")
            .w_full()
            .pb(S8)
            .max_h(MAX_HEIGHT)
            .scroll(rune::ScrollSpec { stick_bottom: true })
            .child_exit(motion::fade(motion::SETTLE_PAIR))
            .child(items),
    )
}

#[expect(
    clippy::fn_params_excessive_bools,
    clippy::too_many_lines,
    reason = "the queued-message card composes its preview, controls, and motion state"
)]
fn card(
    input: &QueuedInputSummary,
    held: bool,
    capacity: Option<&CapacityWait>,
    connected: bool,
    theme: &Theme,
) -> El {
    let run = input.run;
    let display = input.text.clone();
    let attachments = input.attachments;
    let state = if held {
        "Held after an interrupt · release or send to run".to_owned()
    } else if let Some(wait) = capacity {
        format!("Queued · waiting for {} capacity", wait.group)
    } else {
        "Queued".to_owned()
    };
    let label = match attachments {
        0 => state,
        1 => format!("{state} · 1 attachment"),
        n => format!("{state} · {n} attachments"),
    };
    let actions = row()
        .key("actions")
        .gap(S2)
        .center_y()
        .group_opacity(0.0, 1.0)
        .child(
            rune_kit::IconButton::new(&ui::PENCIL)
                .help("Edit in the composer")
                .variant(IconButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .disabled(!connected)
                .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.composer_edit_queued(run, tx);
                })
                .build(&theme.kit)
                .key("edit"),
        )
        .child(
            rune_kit::IconButton::new(&ui::CLOSE)
                .help("Remove from queue")
                .variant(IconButtonVariant::GhostMuted)
                .control_size(Size::Micro.kit())
                .disabled(!connected)
                .on_press_tx(move |desktop: &mut Desktop, tx: &mut Tx| {
                    desktop.composer_remove_queued(run, tx);
                })
                .build(&theme.kit)
                .key("remove"),
        );
    let header = row()
        .key("header")
        .w_full()
        .gap(S8)
        .center_y()
        .child(
            text(label)
                .font(theme.micro_medium)
                .color(theme.faint)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate(),
        )
        .child(actions);
    let bubble = col()
        .key("bubble")
        .role("listitem")
        .label(format!("Queued: {display}"))
        .min_w(0.0)
        .shrink()
        .pl(S12)
        .pr(S8)
        .pt(S4)
        .pb(S8)
        .radius(RADIUS_SURFACE)
        .border(HAIRLINE, theme.border_dashed)
        .border_dash(4.0, 3.0)
        .child(header)
        .children((!display.is_empty()).then(|| {
            text(display)
                .font(theme.ui)
                .color(theme.muted)
                .pr(S4)
                .wrap()
                .max_lines(PREVIEW_LINES)
        }));
    row()
        .key(format!("queued-{run}"))
        .w_full()
        .justify_end()
        .hover_group()
        .transition(motion::tucked_deck())
        .child(el().w_frac(1.0 - BUBBLE_FRAC).a11y_hidden())
        .child(bubble)
}

impl Desktop {
    /// Takes a queued message back out of the queue and prepends it to the
    /// composer, so it can be changed and sent again. A message whose run
    /// already started stays in the transcript, and the composer is untouched.
    pub fn composer_edit_queued(&mut self, run: RunId, tx: &mut Tx) {
        let Some(thread) = self.model.selection.selected() else {
            return;
        };
        let sent = self.spawn_rpc(
            move |live| async move {
                live.client
                    .request(&RemoveQueuedInput { thread, run })
                    .await
            },
            move |desktop, tx, result| match result {
                Ok(input) => {
                    let environment = desktop.model.active_env_key().to_owned();
                    desktop.restore_submission_direct(
                        environment,
                        PendingSubmission {
                            target: SubmissionTarget::Thread(thread),
                            draft: viz_client::draft::decode(&input.prompt),
                        },
                    );
                    if desktop.model.selection.selected() == Some(thread) {
                        tx.focus("draft", false);
                    }
                }
                Err(viz_client::Error::Closed(_)) => {}
                Err(error) => desktop.show_toast(
                    tx,
                    "Couldn’t edit the queued message",
                    Some(viz_client::report(&error)),
                    ui::Tone::Warning,
                ),
            },
        );
        if !sent {
            self.show_toast(tx, "Offline", None, ui::Tone::Warning);
        }
    }

    /// Cancels a queued message before it runs.
    pub fn composer_remove_queued(&mut self, run: RunId, tx: &mut Tx) {
        let Some(thread) = self.model.selection.selected() else {
            return;
        };
        self.spawn_rpc_toast(
            "Couldn’t remove the queued message",
            Some(tx),
            move |live| async move {
                live.client
                    .request(&RemoveQueuedInput { thread, run })
                    .await
            },
        );
    }
}
