use viz_client::protocol::{QueuedInput, QueuedInputSummary, RunId, ThreadId};

use super::{App, Choice};
use crate::picker::{Item, Picker};

pub fn queue(app: &App) -> &[QueuedInputSummary] {
    app.state
        .as_ref()
        .map_or(&[], |state| state.queue.as_slice())
}

pub(super) fn open_queue(app: &mut App) {
    if queue(app).is_empty() {
        app.flash("Nothing is queued");
        return;
    }
    let mut items = Vec::new();
    for input in queue(app) {
        let text = input.text.clone();
        let attachments = input.attachments;
        if attachments == 0 {
            items.push(Item {
                label: text.clone(),
                detail: "edit in the editor".to_owned(),
                current: false,
                value: Choice::Unqueue {
                    run: input.run,
                    edit: true,
                },
            });
        }
        items.push(Item {
            label: text,
            detail: match attachments {
                0 => "remove from the queue".to_owned(),
                n => format!("remove from the queue · {n} attached"),
            },
            current: false,
            value: Choice::Unqueue {
                run: input.run,
                edit: false,
            },
        });
    }
    app.pick = Some(Picker::new("Queued messages", items));
}

pub(super) fn edit_last_queued(app: &mut App) {
    let Some(input) = queue(app).last() else {
        app.flash("Nothing is queued");
        return;
    };
    if input.attachments != 0 {
        app.flash("Attachments can't be edited here: /queue to remove it");
        return;
    }
    let run = input.run;
    unqueue(app, run, true);
}

pub(super) fn unqueue(app: &mut App, run: RunId, edit: bool) {
    if let Some(thread) = app.thread {
        app.unqueue_request(thread, run, edit);
    }
}

pub(super) fn on_unqueued(app: &mut App, thread: ThreadId, input: &QueuedInput, edit: bool) {
    if !edit {
        app.flash("Removed from the queue");
        return;
    }
    let text = input.prompt.display_text();
    if app.thread != Some(thread) {
        app.say(ratatui::text::Line::styled(
            format!("Unqueued from another thread: {text}"),
            crate::theme::dim(),
        ));
        return;
    }
    let current = app.editor.text().trim_end().to_owned();
    if current.is_empty() {
        app.editor.set_text(text);
    } else {
        app.editor.set_text(format!("{text}\n\n{current}"));
    }
    app.completion = None;
    super::draft::track_draft(app);
}
