//! Messages waiting in the thread's queue for the running turn to stop.

use viz_client::protocol::{QueuedInput, QueuedInputSummary, RunId, ThreadId};

use super::{App, Choice, Effect, Job};
use crate::picker::{Item, Picker};

impl App {
    /// The selected thread's queued inputs, oldest first.
    pub fn queue(&self) -> &[QueuedInputSummary] {
        self.state
            .as_ref()
            .map_or(&[], |state| state.queue.as_slice())
    }

    /// Lists queued messages to edit or remove.
    pub(super) fn open_queue(&mut self) {
        if self.queue().is_empty() {
            self.flash("Nothing is queued");
            return;
        }
        let mut items = Vec::new();
        for input in self.queue() {
            let text = input.text.clone();
            let attachments = input.attachments;
            if attachments == 0 {
                items.push(Item {
                    label: text.clone(),
                    detail: "edit in the editor".to_owned(),
                    preview: None,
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
                preview: None,
                current: false,
                value: Choice::Unqueue {
                    run: input.run,
                    edit: false,
                },
            });
        }
        self.pick = Some(Picker::new("Queued messages", items));
    }

    /// Moves the newest queued message back into the editor (`alt+↑`).
    pub(super) fn edit_last_queued(&mut self) {
        let Some(input) = self.queue().last() else {
            self.flash("Nothing is queued");
            return;
        };
        if input.attachments != 0 {
            self.flash("Attachments can't be edited here: /queue to remove it");
            return;
        }
        let run = input.run;
        self.unqueue(run, true);
    }

    pub(super) fn unqueue(&mut self, run: RunId, edit: bool) {
        if let Some(thread) = self.thread {
            self.effects
                .push(Effect::Job(Job::Unqueue { thread, run, edit }));
        }
    }

    /// Puts an edited message back in the editor, ahead of anything typed
    /// since. Mentions come back as plain text, as with a restored draft.
    pub(super) fn on_unqueued(&mut self, thread: ThreadId, input: &QueuedInput, edit: bool) {
        if !edit {
            self.flash("Removed from the queue");
            return;
        }
        let text = input.prompt.display_text();
        if self.thread != Some(thread) {
            // The thread was left while the request was in flight: keep the
            // text in scrollback rather than editing it into another thread.
            self.say(ratatui::text::Line::styled(
                format!("Unqueued from another thread: {text}"),
                crate::theme::dim(),
            ));
            return;
        }
        let current = self.editor.text().trim_end().to_owned();
        if current.is_empty() {
            self.editor.set_text(text);
        } else {
            self.editor.set_text(format!("{text}\n\n{current}"));
        }
        self.completion = None;
        self.track_draft();
    }
}

#[cfg(test)]
mod tests {
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use viz_client::protocol::{
        AttachmentCapabilities, Prompt, QueuedInput, RunId, ThreadId, ThreadState, ThreadStatus,
    };

    use super::super::{Effect, Job, tests::app};

    fn queued(text: &str, run: u128) -> QueuedInput {
        QueuedInput {
            run: RunId::from_u128(run),
            prompt: Prompt::new(text),
        }
    }

    #[test]
    fn alt_up_moves_the_newest_queued_message_back_ahead_of_typed_text() {
        let thread = ThreadId::from_u128(1);
        let mut app = app();
        app.thread = Some(thread);
        app.state = Some(ThreadState {
            status: ThreadStatus::Working,
            harness: "echo".into(),
            project: None,
            worktree: None,
            cwd: "/tmp".into(),
            options: Vec::new(),
            commands: Vec::new(),
            attachments: AttachmentCapabilities::default(),
            live: None,
            usage: None,
            requests: Vec::new(),
            requests_next: None,
            queue: vec![queued("first", 1).into(), queued("second", 2).into()],
            queue_next: None,
            held: false,
            setup_failure: None,
            capacity: None,
        });
        app.take_effects();
        app.editor.insert("typed");
        app.key(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
        let effects = app.take_effects();
        assert!(
            effects.iter().any(|effect| matches!(
                effect,
                Effect::Job(Job::Unqueue { run, edit: true, .. }) if *run == RunId::from_u128(2)
            )),
            "expected the newest queued run to be unqueued, got {effects:?}"
        );

        app.on_unqueued(thread, &queued("second", 2), true);
        assert_eq!(app.editor.text(), "second\n\ntyped");
    }
}
