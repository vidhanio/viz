//! Ephemeral live-state clearing for disconnected or restarted daemons.

use std::sync::Arc;

use viz_protocol::{HarnessPresence, ThreadId, ThreadStatus};

use super::Workspace;

const fn is_transient_status(status: ThreadStatus) -> bool {
    match status {
        ThreadStatus::Working | ThreadStatus::Steering | ThreadStatus::WaitingQuestion => true,
        ThreadStatus::Idle | ThreadStatus::Error => false,
    }
}

impl Workspace {
    /// Clears ephemeral live state so a dead daemon leaves no ghost state.
    pub(crate) fn clear_ephemeral_live_state(&mut self) {
        let mut changed = false;
        let ids: Vec<ThreadId> = self.threads.keys().cloned().collect();
        for id in ids {
            let view_changed = self.threads.get_mut(&id).is_some_and(|view| {
                let view = Arc::make_mut(view);
                let overlay_changed = if view.overlay.is_empty() {
                    false
                } else {
                    view.overlay.clear();
                    true
                };
                let detail = Arc::make_mut(&mut view.detail);
                let question_changed = detail.pending_question.take().is_some();
                let turn_changed = detail.running_turn.take().is_some();
                let presence_changed = detail.presence != HarnessPresence::Closed;
                if presence_changed {
                    detail.presence = HarnessPresence::Closed;
                }
                let options_changed = !detail.available_options.is_empty();
                if options_changed {
                    detail.available_options.clear();
                }
                let commands_changed = !detail.commands.is_empty();
                if commands_changed {
                    detail.commands.clear();
                }
                let status_changed = is_transient_status(detail.summary.status);
                if status_changed {
                    detail.summary.status = ThreadStatus::Idle;
                }
                overlay_changed
                    || question_changed
                    || turn_changed
                    || presence_changed
                    || options_changed
                    || commands_changed
                    || status_changed
            });
            if view_changed {
                self.bump_existing_thread(&id);
                changed = true;
            }
        }
        if let Some(snapshot) = &mut self.snapshot {
            let snapshot = Arc::make_mut(snapshot);
            for summary in &mut snapshot.threads {
                if is_transient_status(summary.status) {
                    summary.status = ThreadStatus::Idle;
                    changed = true;
                }
            }
        }
        if changed {
            self.bump_workspace();
        }
    }
}

#[cfg(test)]
mod tests {
    use viz_protocol::{
        DeltaKind, EntryId, HarnessOption, HarnessPresence, OptionKind, Prompt, Question,
        RequestId, SlashCommand, StreamOverlay, SubscriptionId, ThreadBaseline, ThreadDetail,
        ThreadId, ThreadSettings, ThreadStatus, ThreadSummary, TurnId, TurnOrigin, TurnStatus,
        TurnSummary, WorkspaceSnapshot,
    };

    use super::Workspace;
    use crate::workspace::ThreadView;

    fn summary(id: ThreadId, status: ThreadStatus) -> ThreadSummary {
        ThreadSummary {
            id,
            title: "Thread".into(),
            repo: "/repo".into(),
            cwd: "/repo".into(),
            worktree: None,
            harness: None,
            settings: ThreadSettings::default(),
            parent: None,
            bot: None,
            archived: false,
            unread: false,
            status,
            updated_at: 0,
        }
    }

    fn detail(summary: ThreadSummary) -> ThreadDetail {
        let thread_id = summary.id.clone();
        ThreadDetail {
            summary,
            available_options: vec![HarnessOption {
                id: "model".into(),
                name: "Model".into(),
                description: None,
                category: None,
                kind: OptionKind::Boolean { value: false },
            }],
            commands: vec![SlashCommand {
                name: "review".into(),
                description: None,
            }],
            pending_question: Some(Question::Form {
                id: RequestId::new(),
                message: "answer".into(),
                fields: Vec::new(),
            }),
            running_turn: Some(TurnSummary {
                id: TurnId::new(),
                thread_id,
                seq: 1,
                status: TurnStatus::Running,
                prompt: Prompt {
                    text: "work".into(),
                    attachments: Vec::new(),
                },
                origin: TurnOrigin::User,
                error: None,
                usage: None,
                created_at: 0,
                ended_at: None,
            }),
            presence: HarnessPresence::Ready,
        }
    }

    fn view(status: ThreadStatus) -> (ThreadId, ThreadSummary, ThreadView) {
        let id = ThreadId::new();
        let summary = summary(id.clone(), status);
        let view = ThreadView::from_baseline(ThreadBaseline {
            subscription_id: SubscriptionId::new(),
            revision: 0,
            detail: Box::new(detail(summary.clone())),
            entries: Vec::new(),
            turns: Vec::new(),
            overlay: Some(StreamOverlay {
                entry_id: EntryId::new(),
                kind: DeltaKind::Text,
                text: "partial".into(),
            }),
            has_more: false,
        });
        (id, summary, view)
    }

    #[test]
    fn disconnect_preserves_error_status_and_normalizes_transient_live_statuses() {
        let (error_id, error_summary, error_view) = view(ThreadStatus::Error);
        let (working_id, working_summary, working_view) = view(ThreadStatus::Working);
        let (steering_id, steering_summary, steering_view) = view(ThreadStatus::Steering);
        let (waiting_id, waiting_summary, waiting_view) = view(ThreadStatus::WaitingQuestion);
        let mut workspace = Workspace::from_snapshot(WorkspaceSnapshot {
            threads: vec![
                error_summary,
                working_summary,
                steering_summary,
                waiting_summary,
            ],
            pinned_repos: Vec::new(),
            harnesses: Vec::new(),
            bots: Vec::new(),
            subscriptions: Vec::new(),
        });
        workspace.insert_view(error_id.clone(), error_view);
        workspace.insert_view(working_id.clone(), working_view);
        workspace.insert_view(steering_id.clone(), steering_view);
        workspace.insert_view(waiting_id.clone(), waiting_view);
        let workspace_rev = workspace.workspace_rev();
        let error_rev = workspace.thread_rev(&error_id).expect("error view rev");

        workspace.clear_ephemeral_live_state();

        let error_view = workspace.thread(&error_id).expect("error view");
        assert_eq!(error_view.detail().summary.status, ThreadStatus::Error);
        assert!(error_view.detail().pending_question.is_none());
        assert!(error_view.detail().running_turn.is_none());
        assert_eq!(error_view.detail().presence, HarnessPresence::Closed);
        assert_eq!(error_view.detail().available_options, Vec::new());
        assert_eq!(error_view.detail().commands, Vec::new());
        assert!(error_view.overlay().is_empty());
        assert_eq!(
            workspace
                .thread_summary(&error_id)
                .map(|summary| summary.status),
            Some(ThreadStatus::Error)
        );
        for id in [working_id, steering_id, waiting_id] {
            assert_eq!(
                workspace.thread(&id).expect("view").detail().summary.status,
                ThreadStatus::Idle
            );
            assert_eq!(
                workspace.thread_summary(&id).map(|summary| summary.status),
                Some(ThreadStatus::Idle)
            );
        }
        assert!(workspace.thread_rev(&error_id).expect("rev") > error_rev);
        assert!(workspace.workspace_rev() > workspace_rev);
    }
}
