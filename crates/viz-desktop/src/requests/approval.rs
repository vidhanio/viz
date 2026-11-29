//! Pending permission cards with the offered ACP choices.

use rune::{El, ScrollSpec, Tx, icon, row, text};
use rune_kit::ButtonVariant;
use viz_client::protocol::{PermissionKind, RequestAnswer, RequestBody, RunRequest};

use super::Digits;
use crate::{
    app::Desktop,
    model::{TimelineItem, requests::pending},
    theme::{ICON_SMALL, S4, S8, S12, Size, Theme},
    ui,
    update::{Msg, requests::RequestMsg},
};

pub fn approval_rows<'a>(app: &'a Desktop, t: &'a Theme) -> impl Iterator<Item = El> + 'a {
    pending(&app.model).filter_map(|request| card(app, request, t))
}

fn card(app: &Desktop, request: &RunRequest, t: &Theme) -> Option<El> {
    let RequestBody::Permission {
        call,
        title,
        options,
    } = &request.body
    else {
        return None;
    };
    let id = request.id;
    let sending = app.model.requests.sending.contains(&id);
    let disabled = sending || !app.model.connected();
    let detail = detail(app, call, title);
    let shortcut_options = options
        .iter()
        .map(|option| option.id.clone())
        .collect::<Vec<_>>();
    Some(
        ui::Card::Surface
            .build(t)
            .key(format!("approval-{id}"))
            .gap(S8)
            .padding(S12)
            .w_full()
            .transition(crate::motion::tucked_deck())
            .child(
                row()
                    .gap(S4)
                    .center_y()
                    .child(icon(&ui::SHIELD, ICON_SMALL).color(t.warning))
                    .child(
                        text(if sending {
                            "Sending answer…"
                        } else {
                            "Waiting for approval"
                        })
                        .font(t.small)
                        .color(t.warning),
                    ),
            )
            .child(text(title).font(t.body).color(t.text))
            .children(detail.map(|detail| {
                ui::Card::Recessed
                    .frame(t)
                    .key(format!("approval-detail-{id}"))
                    .max_h(160.0)
                    .scroll(ScrollSpec {
                        stick_bottom: false,
                    })
                    .scroll_anchor()
                    .child(rune::col().padding(S8).child(ui::code(&detail, t)))
            }))
            .child(
                row()
                    .gap(S4)
                    .wrap()
                    .children(options.iter().enumerate().map(|(index, option)| {
                        let option_id = option.id.clone();
                        super::choice_button(&option.label, index, disabled, Digits::Alt)
                            .variant(if matches!(option.kind, PermissionKind::AllowOnce) {
                                ButtonVariant::Submit
                            } else {
                                ButtonVariant::Ghost
                            })
                            .control_size(Size::Compact.kit())
                            .on_press_tx(move |app: &mut Desktop, tx| {
                                choose(app, id, option_id.clone(), tx);
                            })
                            .build(&t.k)
                    })),
            )
            .on_key(move |app: &mut Desktop, event, tx| {
                !disabled
                    && super::on_digit(
                        app,
                        event,
                        tx,
                        Digits::Bare,
                        shortcut_options.iter(),
                        |app, option, tx| choose(app, id, option.clone(), tx),
                    )
            }),
    )
}

fn choose(
    app: &mut Desktop,
    id: viz_client::protocol::HarnessRequestId,
    option: String,
    tx: &mut Tx,
) {
    app.dispatch(
        Msg::Requests(RequestMsg::Answer(id, RequestAnswer::Permission { option })),
        tx,
    );
}

/// The command, edited files, or input the permission covers.
///
/// Edits list each path with its line counts rather than the new text: a
/// permission for writing a large file rebuilt the full file contents into
/// one string on every frame while the card was up.
fn detail(app: &Desktop, call: &str, title: &str) -> Option<String> {
    let transcript = app.model.transcript();
    let tool = transcript
        .acp_partial
        .iter()
        .rev()
        .chain(transcript.items.iter().rev())
        .find_map(|item| match item {
            TimelineItem::Tool(tool) if tool.record.id == call => Some(tool),
            _ => None,
        });
    tool.map(|tool| {
        if let Some(command) = &tool.input {
            return command.clone();
        }
        if tool.record.diffs().next().is_some() {
            return tool
                .record
                .diffs()
                .map(|diff| {
                    if diff.old_text.is_none() {
                        format!("{}  (new file, +{})", diff.path, diff.added)
                    } else {
                        format!("{}  (+{} −{})", diff.path, diff.added, diff.removed)
                    }
                })
                .collect::<Vec<_>>()
                .join("\n");
        }
        tool.pending_input
            .clone()
            .unwrap_or_else(|| tool.summary.clone())
    })
    .filter(|text| !text.is_empty() && text != title)
}
