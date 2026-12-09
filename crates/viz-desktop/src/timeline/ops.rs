//! Direct timeline disclosure, history pagination, entry hydration, file and
//! attachment previews, links, and task cancellation on [`Desktop`].

use std::{mem, ops::Range, path::PathBuf};

use rune::Tx;
use viz_client::{
    Client,
    content::DownloadedContent,
    protocol::{
        CancelChild, EntryAnchor, EntryData, EntryId, EntryPage, FileBody, FileContent, FileRoot,
        LineWindow, ListEntries, PromptAttachment, ReadFile, SendInput, ThreadId, VizUri, WorkItem,
        limits,
    },
};

use super::file_preview::{FilePreview, FilePreviewBody, PreviewFile, PreviewLines};
use crate::{
    app::Desktop,
    state::{
        AsyncSlot, EntryAction, EntryFetch, HistoryRequest, HistoryWindow, MediaFetch,
        MessageTarget, Model, PendingHistory, Ticket, TimelineItem, Transcript,
        timeline::AttachmentRead,
    },
    ui::Tone,
};

const FILE_PREVIEW_WINDOW: u32 = 192;

impl Desktop {
    /// Cancels a task; its new state arrives with the workspace's deltas.
    pub fn timeline_cancel_child(&mut self, task: ThreadId, tx: &mut Tx) {
        self.spawn_rpc_toast("Request failed", Some(tx), move |live| async move {
            live.client
                .request(&CancelChild {
                    thread: task,
                    parent: None,
                })
                .await
        });
        self.finish_mutation(Some(tx), true);
    }

    pub fn timeline_toggle_fold(
        &mut self,
        key: &str,
        default_open: bool,
        anchor: Option<String>,
        tx: Option<&mut Tx>,
    ) {
        let opening = !self.model.is_fold_open(key, default_open);
        self.model
            .set_fold(self.model.selection.selected(), key.to_owned(), opening);
        if opening {
            let target = key.strip_suffix("-full").unwrap_or(key);
            if let Some((entry, full)) = self
                .model
                .transcript()
                .into_iter()
                .flat_map(|transcript| &transcript.items)
                .find(|item| item.key() == target)
                .and_then(TimelineItem::partial_entry)
                && full <= limits::AUTO_HYDRATE_ENTRY_BYTES
            {
                self.request_entry_direct(target.to_owned(), entry);
            }
        }
        if let Some(tx) = tx {
            if let Some(anchor) = anchor {
                tx.keep_on_screen(anchor);
            }
            self.finish_mutation(Some(tx), true);
        } else {
            self.finish_mutation(None, true);
        }
    }

    pub fn timeline_toggle_changed_folders(
        &mut self,
        keys: Vec<String>,
        expand: bool,
        tx: &mut Tx,
    ) {
        let thread = self.model.selection.selected();
        for key in keys {
            self.model.set_fold(thread, key, expand);
        }
        self.finish_mutation(Some(tx), true);
    }

    pub fn timeline_toggle_code_wrap(&mut self, key: String) {
        self.model.timeline.toggle_wrapped_code(key);
        self.finish_mutation(None, true);
    }

    pub fn timeline_toggle_plan_menu(&mut self, key: String) {
        if self.model.timeline.open_plan_menu.as_deref() == Some(key.as_str()) {
            self.model.timeline.open_plan_menu = None;
        } else {
            self.model.timeline.open_plan_menu = Some(key);
        }
        self.finish_mutation(None, true);
    }

    pub fn timeline_close_plan_menu(&mut self, tx: Option<&mut Tx>) {
        self.model.timeline.open_plan_menu = None;
        self.finish_mutation(tx, true);
    }

    pub fn timeline_set_far_from_bottom(&mut self, far: bool) {
        self.model.timeline.far_from_bottom = far;
        if !far {
            self.model.timeline.unseen_activity = false;
        }
        self.finish_mutation(None, true);
    }

    pub fn timeline_scroll_to_end(&mut self, mut tx: Option<&mut Tx>) {
        if let Some(thread) = self.model.selection.selected()
            && self.model.detached()
        {
            let open = self.model.cache.open_thread_mut(thread);
            open.history = None;
            open.pending_history = None;
            self.model.timeline.bump_fold_rev();
            self.end_history_recall();
        }
        self.model.timeline.far_from_bottom = false;
        self.model.timeline.unseen_activity = false;
        let key = self.model.timeline_page_key();
        if let Some(tx) = tx.as_deref_mut() {
            tx.scroll_to_bottom(key);
        } else if let Some(ui) = self.ui() {
            ui.update(move |_: &mut Self, tx: &mut Tx| {
                tx.scroll_to_bottom(key);
            });
        }
        self.finish_mutation(tx, true);
    }

    pub fn timeline_load_earlier(&mut self) {
        self.load_history_direction(true);
    }

    pub fn timeline_load_later(&mut self) {
        self.load_history_direction(false);
    }

    fn load_history_direction(&mut self, earlier: bool) {
        if self.model.history_request().is_some() || !self.model.connected() {
            return;
        }
        let Some(thread) = self.model.selection.selected() else {
            return;
        };
        let anchor = if earlier {
            self.model
                .transcript()
                .and_then(|transcript| transcript.before)
                .map(|entry| EntryAnchor::Before { entry })
        } else {
            self.model
                .open_thread()
                .and_then(|open| open.history.as_ref())
                .and_then(|window| window.after)
                .map(|entry| EntryAnchor::After { entry })
        };
        if let Some(anchor) = anchor {
            self.request_history_direct(thread, anchor);
            self.finish_mutation(None, true);
        }
    }

    /// Resolves a search hit in the current window or fetches one centered
    /// page.
    pub(crate) fn continue_message_jump(&mut self, tx: Option<&mut Tx>) {
        let Some((thread, entry)) = self.model.palette.message_jump else {
            return;
        };
        if self.model.selection.selected() != Some(thread) {
            if self.model.selection.watch.requested() == Some(thread) {
                return;
            }
            self.model.palette.message_jump = None;
            return;
        }
        if self.model.is_loading() {
            return;
        }
        self.model.palette.message_jump = None;
        if let Some(target) = self
            .model
            .transcript()
            .and_then(|transcript| crate::state::message_row(transcript, entry))
        {
            if matches!(
                self.model.history_request(),
                Some(EntryAnchor::Around { .. })
            ) {
                self.finish_history_request(thread);
            }
            self.reveal_message_direct(thread, target, tx);
        } else if self.model.connected() {
            self.request_history_direct(thread, EntryAnchor::Around { entry });
        }
    }

    pub(crate) fn request_history_direct(&mut self, thread: ThreadId, anchor: EntryAnchor) {
        if self.model.history_request() == Some(anchor) {
            return;
        }
        if self.model.selection.watch.live() != Some(thread) {
            return;
        }
        let request = HistoryRequest {
            anchor,
            ticket: self.model.tickets.next(),
        };
        self.begin_history_request(thread, request);
        let sent = self.spawn_rpc(
            move |live| async move {
                live.client
                    .request(&ListEntries {
                        thread,
                        anchor,
                        limit: None,
                    })
                    .await
            },
            move |desktop, tx, page| {
                if desktop.model.selection.watch.live() != Some(thread)
                    || desktop.model.selection.selected() != Some(thread)
                {
                    return;
                }
                desktop.apply_history_loaded_direct(thread, request, page, tx);
            },
        );
        if !sent {
            self.finish_history_request(thread);
        }
    }

    /// Records an outstanding history read and retains every revision the
    /// thread watch delivers until that page is installed.
    fn begin_history_request(&mut self, thread: ThreadId, request: HistoryRequest) {
        self.model.cache.open_thread_mut(thread).pending_history =
            Some(PendingHistory::new(request));
    }

    /// Drops the outstanding request.
    fn finish_history_request(&mut self, thread: ThreadId) {
        if let Some(open) = self.model.cache.open_thread_existing_mut(thread) {
            open.pending_history = None;
        }
    }

    /// Installs a history page if it answers the outstanding `request`.
    fn apply_history_loaded_direct(
        &mut self,
        thread: ThreadId,
        request: HistoryRequest,
        page: viz_client::Result<EntryPage>,
        tx: &mut Tx,
    ) {
        let outstanding = self
            .model
            .open_thread()
            .and_then(|open| open.pending_history.as_ref())
            .is_some_and(|pending| pending.request() == request);
        if self.model.selection.selected() != Some(thread) || !outstanding {
            return;
        }
        let mut page = match page {
            Ok(page) => page,
            Err(error) => {
                self.finish_history_request(thread);
                let detail = Some(viz_client::report(&error));
                self.show_toast(tx, "Couldn’t load message history", detail, Tone::Danger);
                return;
            }
        };
        // The page and the live watch travel over different streams, so the
        // page may carry a row older than a revision the watch already
        // applied. Reconcile before any anchor path builds a window from it.
        let open = self.model.cache.open_thread_mut(thread);
        open.reconcile_page(&mut page.entries);
        open.pending_history = None;
        match request.anchor {
            EntryAnchor::Before { entry } => self.install_earlier_page(thread, entry, &page),
            EntryAnchor::Around { entry } => self.install_page_around(thread, entry, &page, tx),
            EntryAnchor::After { .. } => self.install_later_page(thread, &page, tx),
            EntryAnchor::Latest => {}
        }
    }

    /// Prepends an older page; a detached window parked at its bottom keeps
    /// reading forward.
    fn install_earlier_page(&mut self, thread: ThreadId, before: EntryId, page: &EntryPage) {
        let open = self.model.cache.open_thread_mut(thread);
        let transcript = open
            .history
            .as_mut()
            .map_or(&mut open.transcript, |window| &mut window.transcript);
        transcript.prepend(page);
        if page.before == Some(before) {
            transcript.before = None;
        }
        let next_after = open
            .history
            .as_ref()
            .filter(|window| window.at_bottom == Some(true))
            .and_then(|window| window.after);
        if let Some(entry) = next_after {
            self.request_history_direct(thread, EntryAnchor::After { entry });
        }
    }

    /// Opens a detached window centered on `entry` and reveals it.
    fn install_page_around(
        &mut self,
        thread: ThreadId,
        entry: EntryId,
        page: &EntryPage,
        tx: &mut Tx,
    ) {
        let transcript = Transcript::from_entries(&page.entries, page.before);
        let Some(target) = crate::state::message_row(&transcript, entry) else {
            self.show_toast(tx, "Message is no longer available", None, Tone::Warning);
            return;
        };
        self.model.cache.open_thread_mut(thread).history = Some(HistoryWindow {
            transcript,
            after: page.after,
            at_bottom: None,
        });
        self.model.timeline.far_from_bottom = false;
        self.model.timeline.bump_fold_rev();
        self.end_history_recall();
        self.reveal_message_direct(thread, target, Some(tx));
    }

    /// Appends a newer page to the detached window, reattaching to the live
    /// transcript once the window reaches its tail.
    fn install_later_page(&mut self, thread: ThreadId, page: &EntryPage, tx: &mut Tx) {
        let open = self.model.cache.open_thread_mut(thread);
        let Some(window) = &mut open.history else {
            return;
        };
        window.transcript.append(&page.entries);
        window.after = page.after;
        if window.after.is_none() {
            open.history = None;
            self.model.timeline.bump_fold_rev();
            self.end_history_recall();
            tx.scroll_to_bottom(self.model.timeline_page_key());
        }
    }

    fn reveal_message_direct(
        &mut self,
        thread: ThreadId,
        target: MessageTarget,
        tx: Option<&mut Tx>,
    ) {
        for key in target.folds.into_iter().flatten() {
            self.model.set_fold(Some(thread), key, true);
        }
        if let Some(tx) = tx
            && self.model.selection.selected() == Some(thread)
        {
            tx.scroll_center_in_instant(self.model.timeline_page_key(), target.selector);
        }
    }

    pub fn timeline_hydrate_entries(&mut self, requests: Vec<(String, EntryId)>) {
        for (key, entry) in requests {
            self.request_entry_direct(key, entry);
        }
        self.finish_mutation(None, true);
    }

    pub fn timeline_load_images(&mut self, images: Vec<PromptAttachment>) {
        let Some(thread) = self
            .model
            .selection
            .selected()
            .filter(|_| self.model.connected())
        else {
            return;
        };
        for PromptAttachment { id, mime, .. } in images {
            let ticket = self.model.tickets.next();
            let slot = self
                .model
                .cache
                .open_thread_mut(thread)
                .media_slots
                .entry(id.clone())
                .or_default();
            match slot {
                AsyncSlot::Loading(_) | AsyncSlot::Error(_) => continue,
                AsyncSlot::Ready(()) => *slot = AsyncSlot::Idle,
                AsyncSlot::Idle => {}
            }
            let started = slot.begin(ticket);
            let fetch = MediaFetch {
                thread,
                id,
                mime,
                ticket,
            };
            if started && self.model.connection.live.request_media(fetch.clone()) {
                self.spawn_read_attachment(fetch.id.clone(), AttachmentRead::Inline(fetch));
            }
        }
        self.finish_mutation(None, true);
    }

    pub fn timeline_copy_prompt(&mut self, key: String, entry: EntryId, tx: &mut Tx) {
        if let Some(thread) = self
            .model
            .selection
            .selected()
            .filter(|_| self.model.connected())
        {
            self.model
                .timeline
                .entry_actions
                .insert((thread, entry), EntryAction::CopyPrompt);
            self.request_entry_direct(key, entry);
            self.finish_mutation(Some(tx), true);
        }
    }

    pub fn timeline_open_entry_preview(
        &mut self,
        key: String,
        entry: EntryId,
        title: String,
        tx: &mut Tx,
    ) {
        let Some(thread) = self
            .model
            .selection
            .selected()
            .filter(|_| self.model.connected())
        else {
            return;
        };
        let request = self.model.tickets.next();
        self.widgets.file_preview = Some(FilePreview {
            request,
            path: title,
            lines: None,
            source: None,
            body: FilePreviewBody::Loading,
        });
        self.model
            .timeline
            .entry_actions
            .insert((thread, entry), EntryAction::Preview(request));
        self.widgets.preview_image = None;
        self.request_entry_direct(key, entry);
        self.finish_mutation(Some(tx), true);
    }

    pub fn timeline_reply_to(&mut self, source: &str, tx: &mut Tx) {
        let quoted = quote_excerpt(source);
        if quoted.is_empty() {
            return;
        }
        let mut draft = self.take_open_draft();
        let prefix = format!("{quoted}\n\n");
        if draft.text.trim().is_empty() {
            draft.text = prefix;
            draft.pills.clear();
        } else {
            for pill in &mut draft.pills {
                pill.range.start += prefix.len();
                pill.range.end += prefix.len();
            }
            draft.text.insert_str(0, &prefix);
        }
        let text = mem::take(&mut draft.text);
        let pills = mem::take(&mut draft.pills);
        self.model.composer.draft = draft;
        self.replace_draft_with_pills(&text, &pills);
        tx.focus("draft", false);
        self.sync_open_draft();
        self.finish_mutation(Some(tx), false);
    }

    pub fn timeline_open_thread_link(
        &mut self,
        thread: ThreadId,
        environment: Option<String>,
        tx: &mut Tx,
    ) {
        self.model.git.popup = None;
        if let Some(environment) = environment {
            self.open_in_environment(environment, Some(thread), Some(tx));
        } else {
            self.select_thread(thread, Some(tx));
        }
    }

    pub fn timeline_copy_with_feedback(&mut self, key: String, text: String, tx: &mut Tx) {
        self.model.timeline.copied_key = Some(key);
        tx.copy(text);
        self.finish_mutation(Some(tx), true);
    }

    pub fn timeline_open_url(&mut self, url: &str, tx: &mut Tx) {
        if let Some(uri) = VizUri::parse(url) {
            self.open_viz_uri(uri, tx);
        } else if let Some((path, lines)) = crate::timeline::file_preview::parse_file_link(url) {
            self.timeline_open_file_preview(path, lines, tx);
        } else if let Err(error) = tx.open_url(url) {
            self.show_toast(
                tx,
                "Couldn’t open link",
                Some(error.to_string()),
                Tone::Warning,
            );
        }
    }

    pub fn timeline_open_local_file(&mut self, request: Ticket, tx: &mut Tx) {
        let Some(path) = active_preview_file(self, request)
            .filter(|preview| {
                preview.source.as_ref().is_some_and(|file| file.local)
                    && !matches!(
                        preview.body,
                        FilePreviewBody::Loading | FilePreviewBody::Error(_)
                    )
            })
            .map(|preview| PathBuf::from(&preview.path))
        else {
            return;
        };
        let spawned = self.spawn_blocking(
            move || crate::platform::open_local_file(&path),
            move |desktop, tx, res| {
                if let Err(detail) = res {
                    desktop.show_toast(tx, "Couldn’t open file", Some(detail), Tone::Warning);
                }
            },
        );
        if !spawned {
            self.show_toast(tx, "Offline", None, Tone::Warning);
        }
    }

    pub fn timeline_download_file(&mut self, request: Ticket, tx: &mut Tx) {
        let Some((root, path)) = active_preview_file(self, request).and_then(|preview| {
            let file = preview.source.as_ref().filter(|file| !file.local)?;
            Some((file.root.clone(), preview.path.clone()))
        }) else {
            return;
        };
        let sent = self.spawn_rpc(
            move |live| async move { save_file(&live.client, root, &path).await },
            move |desktop, tx, res| {
                if let Err(detail) = res {
                    desktop.show_toast(tx, "Couldn’t download file", Some(detail), Tone::Warning);
                }
            },
        );
        if !sent {
            self.show_toast(tx, "Offline", None, Tone::Warning);
        }
    }

    pub fn timeline_file_preview_visible(&mut self, request: Ticket, rows: Range<usize>) {
        if rows.is_empty() || active_preview_file(self, request).is_none() {
            return;
        }
        let next = self.widgets.file_preview.as_mut().and_then(|preview| {
            let FilePreviewBody::Text { lines, .. } = &mut preview.body else {
                return None;
            };
            if lines.pending {
                lines.visible_while_pending = Some(rows);
                return None;
            }
            let start = lines.next_start(&rows)?;
            let file = preview.source.as_ref()?;
            lines.pending = true;
            Some(PreviewWindow {
                root: file.root.clone(),
                path: preview.path.clone(),
                start,
            })
        });
        if let Some(window) = next {
            self.spawn_read_preview_window(request, window);
        }
        self.finish_mutation(None, true);
    }

    pub fn timeline_open_file_preview(
        &mut self,
        path: String,
        lines: Option<(usize, usize)>,
        tx: &mut Tx,
    ) {
        let request = self.model.tickets.next();
        self.widgets.preview_image = None;
        let mut preview = FilePreview {
            request,
            path,
            lines,
            source: None,
            body: FilePreviewBody::Loading,
        };
        let fetch = match resolve_preview_file(&self.model, &preview.path) {
            Ok((path, source)) => {
                let window = PreviewWindow {
                    root: source.root.clone(),
                    path: path.clone(),
                    start: lines.map_or(0, |(start, _)| start.saturating_sub(13)),
                };
                preview.path = path;
                preview.source = Some(source);
                Some(window)
            }
            Err(error) => {
                preview.body = FilePreviewBody::Error(error.into());
                None
            }
        };
        self.widgets.file_preview = Some(preview);
        if let Some(window) = fetch {
            self.spawn_read_preview_window(request, window);
        }
        self.finish_mutation(Some(tx), true);
    }

    pub fn timeline_open_attachment_preview(&mut self, id: String, name: String, tx: &mut Tx) {
        let request = self.model.tickets.next();
        self.widgets.preview_image = None;
        self.widgets.file_preview = Some(FilePreview {
            request,
            path: name,
            lines: None,
            source: None,
            body: FilePreviewBody::Loading,
        });
        if !self.model.connected() {
            if let Some(preview) = self.widgets.file_preview.as_mut() {
                preview.body = FilePreviewBody::Error("Server is offline.".into());
            }
            self.finish_mutation(Some(tx), true);
            return;
        }
        self.spawn_read_attachment(id, AttachmentRead::Preview(request));
        self.finish_mutation(Some(tx), true);
    }

    pub fn timeline_close_file_preview(&mut self, tx: Option<&mut Tx>) {
        self.widgets.file_preview = None;
        self.widgets.preview_image = None;
        self.finish_mutation(tx, true);
    }

    pub fn timeline_dismiss_error(&mut self, key: String, tx: &mut Tx) {
        self.model.timeline.dismiss_error(key);
        self.model.timeline.bump_fold_rev();
        self.finish_mutation(Some(tx), true);
    }

    pub fn timeline_resume(&mut self, tx: &mut Tx) {
        if self.model.connected()
            && !self.model.busy()
            && let Some(thread) = self.model.selection.selected()
        {
            self.spawn_rpc_toast("Request failed", Some(tx), move |live| async move {
                let resume = SendInput {
                    thread,
                    prompt: None,
                    request_id: None,
                };
                live.client.request(&resume).await
            });
            self.finish_mutation(Some(tx), true);
        }
    }

    pub fn timeline_cancel_subagent(&mut self, session_id: String, tx: &mut Tx) {
        self.timeline_cancel_work(WorkItem::Subagent { session_id }, tx);
    }

    /// Cancels one cancellable terminal, tool call, or subagent of the
    /// selected thread without stopping its turn.
    pub fn timeline_cancel_work(&mut self, item: WorkItem, tx: &mut Tx) {
        if self.model.connected()
            && let Some(thread) = self.model.selection.selected()
        {
            let failure = match item {
                WorkItem::Subagent { .. } => "Couldn’t cancel subagent",
                WorkItem::Terminal { .. } => "Couldn’t cancel terminal",
                WorkItem::ToolCall { .. } => "Couldn’t cancel tool call",
            };
            self.spawn_rpc_toast(failure, Some(tx), move |live| async move {
                let cancel = viz_client::protocol::CancelWork { thread, item };
                live.client.request(&cancel).await
            });
            self.finish_mutation(Some(tx), true);
        }
    }

    pub fn timeline_tick_tool_clock(&mut self, now: i64, tx: &mut Tx) {
        self.model.disclosure.tool_clock = now;
        self.finish_mutation(Some(tx), true);
    }

    fn open_viz_uri(&mut self, uri: VizUri, tx: &mut Tx) {
        match uri {
            VizUri::Thread {
                thread,
                entry: None,
            } => self.open_delegated_thread(thread, tx),
            VizUri::Thread {
                thread,
                entry: Some(entry),
            } => {
                self.model.git.popup = None;
                if self.model.selection.selected() != Some(thread) {
                    self.select_thread(thread, Some(tx));
                }
                self.jump_to_message(thread, entry, tx);
            }
            VizUri::Entry { entry } => {
                if let Some(thread) = self.model.selection.selected() {
                    self.jump_to_message(thread, entry, tx);
                } else {
                    let detail = Some(entry.short());
                    let title = "Open a thread to jump to this entry";
                    self.show_toast(tx, title, detail, Tone::Neutral);
                }
            }
            VizUri::Project { project } => self.open_viz_project_uri(project, tx),
            VizUri::File { path, lines } => {
                let lines = lines.map(|(start, end)| (start.get() as usize, end.get() as usize));
                self.timeline_open_file_preview(path, lines, tx);
            }
            VizUri::Attachment { thread, id } => {
                let name = attachment_name(&self.model, thread, &id);
                self.timeline_open_attachment_preview(id, name, tx);
            }
            VizUri::Model {
                harness,
                model,
                thinking,
            } => {
                let detail = [harness, Some(model), thinking].into_iter().flatten();
                let detail = detail.collect::<Vec<_>>().join(" · ");
                self.show_toast(tx, "Model reference", Some(detail), Tone::Neutral);
            }
            VizUri::Run { run } => {
                self.show_toast(tx, "Run reference", Some(run.short()), Tone::Neutral);
            }
            VizUri::Request { request } => {
                let detail = Some(request.short());
                self.show_toast(tx, "Request reference", detail, Tone::Neutral);
            }
        }
    }

    /// Reveals `entry` in `thread`, fetching a page around it when it is not
    /// in the current window.
    fn jump_to_message(&mut self, thread: ThreadId, entry: EntryId, tx: &mut Tx) {
        self.model.palette.message_jump = Some((thread, entry));
        self.continue_message_jump(Some(tx));
        self.finish_mutation(Some(tx), false);
    }

    fn open_delegated_thread(&mut self, thread: ThreadId, tx: &mut Tx) {
        self.model.git.popup = None;
        let found = self
            .model
            .delegated()
            .iter()
            .find(|item| item.id == thread)
            .map(|item| (item.open_thread(), item.environment.clone()));
        match found {
            Some((Some(child), environment)) => {
                if environment == self.model.active_env_key() {
                    self.select_thread(child, Some(tx));
                } else {
                    self.open_in_environment(environment, Some(child), Some(tx));
                }
            }
            Some((None, _)) => {
                self.show_toast(
                    tx,
                    "Subagent has not started",
                    Some(thread.short()),
                    Tone::Neutral,
                );
            }
            None => self.select_thread(thread, Some(tx)),
        }
    }

    fn open_viz_project_uri(&mut self, project: viz_client::protocol::ProjectId, tx: &mut Tx) {
        let found = self
            .model
            .cache
            .projects()
            .find(|item| item.id == project)
            .map(|item| item.path.clone());
        if let Some(path) = found {
            self.model.sidebar.project_filter = crate::state::ProjectFilter::Project(path);
            self.widgets.sidebar_pane.set_open(true);
            self.finish_mutation(Some(tx), false);
        } else {
            self.show_toast(
                tx,
                "Project not found in this environment",
                Some(project.short()),
                Tone::Warning,
            );
        }
    }

    fn request_entry_direct(&mut self, key: String, entry: EntryId) {
        let Some(thread) = self
            .model
            .selection
            .selected()
            .filter(|_| self.model.connected())
        else {
            return;
        };
        let fetch = EntryFetch {
            thread,
            entry,
            key,
            ticket: self.model.tickets.next(),
        };
        if self.model.connection.live.request_entry(fetch.clone()) {
            self.spawn_read_entry(fetch);
        }
    }

    fn spawn_read_entry(&mut self, fetch: EntryFetch) {
        let thread = fetch.thread;
        let entry = fetch.entry;
        let sent = self.spawn_rpc(
            move |live| async move { fetch_entry(&live.client, thread, entry).await },
            move |desktop, tx, result| {
                let pending = desktop
                    .model
                    .connection
                    .live
                    .pending_entries
                    .get(&(thread, entry));
                if pending == Some(&fetch.ticket) {
                    desktop.apply_entry_loaded_direct(&fetch, result, tx);
                }
            },
        );
        if !sent {
            self.model
                .connection
                .live
                .pending_entries
                .remove(&(thread, entry));
            self.model.timeline.entry_actions.remove(&(thread, entry));
        }
    }

    fn apply_entry_loaded_direct(
        &mut self,
        fetch: &EntryFetch,
        result: Result<HydratedEntry, String>,
        tx: &mut Tx,
    ) {
        let thread = fetch.thread;
        let entry = fetch.entry;
        let next =
            self.model
                .connection
                .live
                .finish_entry(thread, entry, self.model.selection.selected());
        let action = self.model.timeline.entry_actions.remove(&(thread, entry));
        if let Some(EntryAction::Preview(request)) = action {
            self.show_entry_preview(request, result);
        } else {
            match result {
                Ok(hydrated) => {
                    if matches!(action, Some(EntryAction::CopyPrompt))
                        && let EntryData::Prompt { prompt, .. } = hydrated.data.as_ref()
                    {
                        self.model.timeline.copied_key = Some(format!("copy-{}", fetch.key));
                        tx.copy(prompt.display_text());
                    }
                    self.install_hydrated_entry(thread, entry, hydrated);
                }
                Err(error) => {
                    self.show_toast(tx, "Couldn’t load full entry", Some(error), Tone::Danger);
                }
            }
        }
        if let Some(next) = next
            && self.model.connected()
        {
            self.spawn_read_entry(next);
        }
    }

    /// Shows a downloaded entry in the preview modal opened for `request`.
    fn show_entry_preview(&mut self, request: Ticket, result: Result<HydratedEntry, String>) {
        let Some(preview) = self
            .widgets
            .file_preview
            .as_mut()
            .filter(|preview| preview.request == request)
        else {
            return;
        };
        preview.body = match result {
            Ok(hydrated) => entry_preview_text(&hydrated.data).map_or_else(
                || FilePreviewBody::Error("The entry has no displayable output.".into()),
                FilePreviewBody::entry_text,
            ),
            Err(error) => FilePreviewBody::Error(error),
        };
    }

    /// Replaces a trimmed entry in the open transcript and any detached
    /// window. Entries above the auto-hydration limit stay trimmed and are
    /// only ever shown in the preview modal.
    fn install_hydrated_entry(
        &mut self,
        thread: ThreadId,
        entry: EntryId,
        hydrated: HydratedEntry,
    ) {
        let oversized = self.model.selection.selected() == Some(thread)
            && self
                .model
                .transcript()
                .into_iter()
                .flat_map(|transcript| &transcript.items)
                .filter_map(TimelineItem::partial_entry)
                .any(|(id, size)| id == entry && size > limits::AUTO_HYDRATE_ENTRY_BYTES);
        if oversized {
            return;
        }
        let Some(open) = self.model.cache.open_thread_existing_mut(thread) else {
            return;
        };
        let HydratedEntry { rev, data } = hydrated;
        if let Some(window) = &mut open.history {
            window
                .transcript
                .apply_hydration(entry, rev, (*data).clone());
        }
        open.transcript.apply_hydration(entry, rev, *data);
    }

    fn spawn_read_preview_window(&mut self, request: Ticket, window: PreviewWindow) {
        let PreviewWindow { root, path, start } = window;
        let lines = LineWindow {
            start: u32::try_from(start.saturating_add(1)).unwrap_or(u32::MAX),
            count: FILE_PREVIEW_WINDOW,
        };
        let sent = self.spawn_rpc(
            move |live| async move {
                let file = live
                    .client
                    .request(&ReadFile {
                        root: root.clone(),
                        path: path.clone(),
                        window: Some(lines),
                    })
                    .await
                    .map_err(|error| viz_client::report(&error))?;
                let image = if matches!(file.body, FileBody::Image) {
                    let payload = viz_client::content::file(
                        &live.client,
                        root,
                        &file.path,
                        limits::PREVIEW_IMAGE_BYTES,
                    )
                    .await
                    .map_err(|error| viz_client::report(&error))?;
                    Some(payload.bytes)
                } else {
                    None
                };
                Ok(PreviewRead { file, image })
            },
            move |desktop, tx, result| {
                desktop.apply_file_preview_loaded_direct(request, result, tx);
            },
        );
        if !sent
            && let Some(preview) = self.widgets.file_preview.as_mut()
            && preview.request == request
        {
            preview.body = FilePreviewBody::Error("Server disconnected".into());
        }
    }

    fn apply_file_preview_loaded_direct(
        &mut self,
        request: Ticket,
        result: Result<PreviewRead, String>,
        tx: &mut Tx,
    ) {
        let Some(preview) = self
            .widgets
            .file_preview
            .as_mut()
            .filter(|preview| preview.request == request)
        else {
            return;
        };
        let PreviewRead { file, image } = match result {
            Ok(read) => read,
            Err(error) => {
                preview.body = FilePreviewBody::Error(error);
                return;
            }
        };
        preview.path.clone_from(&file.path);
        match file.body {
            FileBody::Text {
                text,
                start_line,
                line_count,
                total_lines,
                ..
            } => {
                let window = PreviewText {
                    text,
                    start: start_line.saturating_sub(1) as usize,
                    line_count: line_count as usize,
                    total_lines: total_lines.map(|total| total as usize),
                    size: file.size,
                };
                self.show_preview_text(request, &window, tx);
            }
            FileBody::Image => {
                if let Some(bytes) = image {
                    preview.body = FilePreviewBody::Image { size: file.size };
                    self.decode_preview_image(&file.mime, bytes);
                } else {
                    preview.body = FilePreviewBody::Error("Couldn’t download preview image".into());
                }
            }
            FileBody::Binary { .. } => {
                preview.body = FilePreviewBody::Binary {
                    mime: file.mime,
                    size: file.size,
                };
            }
        }
    }

    /// Installs one window of a text file preview, scrolling to the requested
    /// line on first load. A window past the end of a file that shrank is
    /// re-read near its new end.
    fn show_preview_text(&mut self, request: Ticket, window: &PreviewText, tx: &mut Tx) {
        let Some(preview) = self.widgets.file_preview.as_mut() else {
            return;
        };
        let (known_count, visible) = if let FilePreviewBody::Text { lines, .. } = &mut preview.body
        {
            (lines.count, lines.visible_while_pending.take())
        } else {
            (0, None)
        };
        let count = window
            .total_lines
            .unwrap_or_else(|| known_count.max(window.start + window.line_count + 64));
        if window.line_count == 0 && count > 0 && window.start >= count {
            if let Some(file) = &preview.source {
                let retry = PreviewWindow {
                    root: file.root.clone(),
                    path: preview.path.clone(),
                    start: count.saturating_sub(32),
                };
                self.spawn_read_preview_window(request, retry);
            }
            return;
        }
        let initial = matches!(preview.body, FilePreviewBody::Loading);
        preview.body = FilePreviewBody::Text {
            lines: PreviewLines::new(&preview.path, &window.text, window.start, count),
            size: window.size,
        };
        if initial
            && let Some(target) = preview
                .lines
                .map(|(line, _)| line.saturating_sub(1))
                .filter(|&line| line > 0)
        {
            crate::timeline::file_preview::scroll_to_line_tx(target, tx);
        }
        if let Some(visible) = visible {
            self.timeline_file_preview_visible(request, visible);
        }
    }

    fn spawn_read_attachment(&mut self, id: String, read: AttachmentRead) {
        let on_done = read.clone();
        let sent = self.spawn_rpc(
            move |live| async move {
                let blob = viz_client::protocol::BlobDigest::try_from(id)
                    .map_err(|error| error.to_string())?;
                viz_client::content::read_blob(&live.client, &blob, limits::ATTACHMENT_TOTAL_BYTES)
                    .await
                    .map_err(|error| viz_client::report(&error))
            },
            move |desktop, _tx, result| {
                desktop.apply_attachment_loaded(on_done, result);
            },
        );
        if !sent {
            self.apply_attachment_loaded(read, Err("Server disconnected".into()));
        }
    }

    fn apply_attachment_loaded(
        &mut self,
        read: AttachmentRead,
        result: Result<DownloadedContent, String>,
    ) {
        match read {
            AttachmentRead::Preview(request) => self.show_attachment_preview(request, result),
            AttachmentRead::Inline(fetch) => self.install_inline_attachment(fetch, result),
        }
    }

    /// Shows a downloaded attachment in the preview modal opened for
    /// `request`.
    fn show_attachment_preview(
        &mut self,
        request: Ticket,
        result: Result<DownloadedContent, String>,
    ) {
        let Some(preview) = self
            .widgets
            .file_preview
            .as_mut()
            .filter(|preview| preview.request == request)
        else {
            return;
        };
        let DownloadedContent { bytes, mime } = match result {
            Ok(content) => content,
            Err(error) => {
                preview.body = FilePreviewBody::Error(error);
                return;
            }
        };
        let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        if mime.starts_with("image/") {
            preview.body = FilePreviewBody::Image { size };
            self.decode_preview_image(&mime, bytes);
        } else if let Ok(text) = String::from_utf8(bytes) {
            let count = text.split_terminator('\n').count();
            preview.body = FilePreviewBody::Text {
                lines: PreviewLines::new(&preview.path, &text, 0, count),
                size,
            };
        } else {
            preview.body = FilePreviewBody::Binary { mime, size };
        }
    }

    /// Releases an inline prompt image download's admission, records and
    /// decodes it if its slot still waits for it, then starts the next queued
    /// download for the open thread.
    fn install_inline_attachment(
        &mut self,
        fetch: MediaFetch,
        result: Result<DownloadedContent, String>,
    ) {
        let promotion = self
            .model
            .connection
            .live
            .finish_media(&fetch, self.model.selection.selected());
        for dropped in &promotion.dropped {
            self.reset_media_slot(dropped);
        }
        if self.media_slot_ticket(&fetch) == Some(fetch.ticket) {
            self.record_inline_attachment(fetch, result);
        }
        if let Some(next) = promotion.next {
            if self.model.connected() && self.media_slot_ticket(&next) == Some(next.ticket) {
                self.spawn_read_attachment(next.id.clone(), AttachmentRead::Inline(next));
            } else {
                // Nothing waits for it any more; free its admission.
                self.install_inline_attachment(next, Err("no longer shown".into()));
            }
        }
    }

    fn record_inline_attachment(
        &mut self,
        fetch: MediaFetch,
        result: Result<DownloadedContent, String>,
    ) {
        let env = self.model.active_env_key().to_owned();
        let MediaFetch {
            thread, id, mime, ..
        } = fetch;
        let decodable = mime.starts_with("image/")
            && matches!(&result, Ok(content) if !content.bytes.is_empty());
        if let Some(open) = self.model.cache.open_thread_existing_mut(thread) {
            let slot = open.media_slots.entry(id.clone()).or_default();
            match &result {
                Ok(_) if decodable => slot.set_ready(()),
                Ok(_) => slot.set_error("Attachment has no image preview"),
                Err(error) => slot.set_error(error.clone()),
            }
        }
        if decodable && let Ok(content) = result {
            self.decode_thread_attachment_image(&env, thread, id, &mime, content.bytes);
        }
    }

    /// The ticket of the load `fetch`'s slot is waiting for, if any.
    fn media_slot_ticket(&self, fetch: &MediaFetch) -> Option<Ticket> {
        self.model
            .cache
            .open_thread(fetch.thread)
            .and_then(|open| open.media_slots.get(&fetch.id))
            .and_then(AsyncSlot::ticket)
    }

    /// Lets a slot whose queued fetch was dropped load again when shown.
    fn reset_media_slot(&mut self, fetch: &MediaFetch) {
        if self.media_slot_ticket(fetch) == Some(fetch.ticket)
            && let Some(open) = self.model.cache.open_thread_existing_mut(fetch.thread)
            && let Some(slot) = open.media_slots.get_mut(&fetch.id)
        {
            *slot = AsyncSlot::Idle;
        }
    }
}

/// A window of lines to read from a previewed file.
struct PreviewWindow {
    root: Option<FileRoot>,
    path: String,
    /// The first 0-based line.
    start: usize,
}

/// A previewed file's metadata, plus its raw bytes when it is an image.
struct PreviewRead {
    file: FileContent,
    image: Option<Vec<u8>>,
}

/// One decoded text window of a previewed file.
struct PreviewText {
    text: String,
    /// The window's first 0-based line.
    start: usize,
    line_count: usize,
    /// Lines in the whole file, when the server reports it.
    total_lines: Option<usize>,
    size: u64,
}

/// A downloaded entry at its revision.
struct HydratedEntry {
    rev: u64,
    data: Box<EntryData>,
}

fn quote_excerpt(source: &str) -> String {
    let lines: Vec<String> = source
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(3)
        .map(|line| {
            let clipped = match line.char_indices().nth(120) {
                Some((end, _)) => format!("{}…", &line[..end]),
                None => line.to_owned(),
            };
            format!("> {clipped}")
        })
        .collect();
    lines.join("\n")
}

fn entry_preview_text(entry: &EntryData) -> Option<String> {
    let tool = match entry {
        EntryData::Prompt {
            prompt: viz_client::protocol::Prompt { text, .. },
            ..
        }
        | EntryData::TaskResult { text, .. } => return Some(text.clone()),
        EntryData::Transcript(entry) => match &entry.body {
            viz_client::protocol::Body::Tool(tool) => tool,
            viz_client::protocol::Body::Plan(plan) => {
                return match &plan.content {
                    viz_client::protocol::PlanContent::Markdown { text, .. } => Some(text.clone()),
                    viz_client::protocol::PlanContent::Items { entries } => Some(
                        entries
                            .iter()
                            .map(|entry| entry.content.as_str())
                            .collect::<Vec<_>>()
                            .join("\n"),
                    ),
                    viz_client::protocol::PlanContent::Removed => None,
                };
            }
            viz_client::protocol::Body::Compaction(notice) => return Some(notice.summary.clone()),
            viz_client::protocol::Body::SessionMessage(message) => {
                return Some(message.text.clone());
            }
            viz_client::protocol::Body::Text(_)
            | viz_client::protocol::Body::Thought(_)
            | viz_client::protocol::Body::Media(_) => return None,
        },
        EntryData::ToolUpdate { record, .. } => record,
        EntryData::Run(_) | EntryData::Continued | EntryData::Resumed => return None,
    };
    tool.full_output_text().or_else(|| {
        let mut output = String::new();
        for diff in tool.diffs() {
            use std::fmt::Write as _;
            writeln!(output, "{}", diff.path).expect("writing to a String cannot fail");
            output.push_str(&diff.new_text);
            output.push('\n');
        }
        (!output.is_empty()).then_some(output)
    })
}

fn resolve_preview_file(model: &Model, path: &str) -> Result<(String, PreviewFile), &'static str> {
    if !model.connected() {
        return Err("Server is offline.");
    }
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("File path is empty.");
    }
    let root = model
        .selection
        .selected()
        .map(|thread| FileRoot::Thread { thread })
        .or_else(|| {
            model.project_path().map(|project| FileRoot::Project {
                project: project.to_owned(),
            })
        });
    if !std::path::Path::new(trimmed).is_absolute() && !trimmed.starts_with('~') && root.is_none() {
        return Err("Select a thread or project to preview relative paths.");
    }
    Ok((
        trimmed.to_owned(),
        PreviewFile {
            root,
            session: model.connection.live.id,
            local: model.connection.live.local_host,
        },
    ))
}

fn active_preview_file(desktop: &Desktop, request: Ticket) -> Option<&FilePreview> {
    let model = &desktop.model;
    desktop.widgets.file_preview.as_ref().filter(|preview| {
        model.connected()
            && preview.request == request
            && preview
                .source
                .as_ref()
                .is_some_and(|file| file.session == model.connection.live.id)
    })
}

/// An attachment's file name from the open transcript, or its id when the
/// prompt that carried it is not loaded.
fn attachment_name(model: &Model, thread: ThreadId, id: &str) -> String {
    let Some(open) = model.cache.open_thread(thread) else {
        return id.to_owned();
    };
    for item in &open.transcript.items {
        if let TimelineItem::User(user) = item
            && let Some(attachment) = user
                .prompt
                .attachments()
                .find(|attachment| attachment.id == id)
        {
            return attachment.name;
        }
    }
    id.to_owned()
}

async fn save_file(content: &Client, root: Option<FileRoot>, path: &str) -> Result<(), String> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path).to_owned();
    let destination = tokio::task::spawn_blocking(move || {
        rfd::FileDialog::new()
            .set_title("Save file")
            .set_file_name(name)
            .save_file()
    })
    .await
    .map_err(|error| viz_client::report(&error))?;
    let Some(destination) = destination else {
        return Ok(());
    };
    let directory = destination.parent().ok_or("Choose a file destination.")?;
    let (file, temporary_path) = tempfile::NamedTempFile::new_in(directory)
        .map_err(|error| viz_client::report(&error))?
        .into_parts();
    let mut file = tokio::fs::File::from_std(file);
    viz_client::content::download_file(content, root, path, &mut file)
        .await
        .map_err(|error| viz_client::report(&error))?;
    drop(file);
    temporary_path
        .persist(&destination)
        .map_err(|error| viz_client::report(&error.error))?;
    Ok(())
}

async fn fetch_entry(
    content: &Client,
    thread: ThreadId,
    entry: EntryId,
) -> Result<HydratedEntry, String> {
    let (rev, data) = viz_client::content::entry_revisioned(
        content,
        thread,
        entry,
        limits::ATTACHMENT_TOTAL_BYTES,
    )
    .await
    .map_err(|error| viz_client::report(&error))?;
    Ok(HydratedEntry {
        rev,
        data: Box::new(data),
    })
}

#[cfg(test)]
mod tests {
    //! A history page can be read before a tool record is replaced but arrive
    //! after the live watch delivered the replacement. The page must not
    //! overwrite the committed revision with the row it was built from.

    use rune::Tx;
    use viz_client::{
        Change, SessionEvent,
        protocol::{
            Entry, EntryAnchor, EntryData, EntryId, EntryPage, Prompt, ThreadChange, ThreadId,
        },
    };

    use crate::{
        app::Desktop,
        state::{
            HistoryRequest, SessionId,
            shell::{ActiveTarget, WatchState},
        },
    };

    const THREAD: ThreadId = ThreadId::from_u128(11);
    const ENTRY: EntryId = EntryId::from_u128(3);
    const TOOL: EntryId = EntryId::from_u128(4);
    const LATER: EntryId = EntryId::from_u128(12);

    fn entry(rev: u64, text: &str) -> Entry {
        entry_with(ENTRY, rev, text)
    }

    fn entry_with(id: EntryId, rev: u64, text: &str) -> Entry {
        Entry {
            id,
            rev,
            full: None,
            data: EntryData::Prompt {
                prompt: Prompt::new(text),
            },
        }
    }

    #[test]
    fn a_page_delivered_after_a_live_revision_keeps_the_revision() {
        let mut desktop = Desktop::detached();
        desktop.model.connection.live.id = SessionId(1);
        desktop.model.selection.target = ActiveTarget::Thread(THREAD);
        desktop.model.selection.watch = WatchState::Live {
            request: viz_client::WatchId::default(),
            thread: THREAD,
        };
        let request = HistoryRequest {
            anchor: EntryAnchor::Around { entry: ENTRY },
            ticket: desktop.model.tickets.next(),
        };
        desktop.begin_history_request(THREAD, request);
        desktop.handle_session_event(
            SessionEvent::Change {
                session: SessionId(1),
                change: Change::Thread {
                    request: viz_client::WatchId::default(),
                    thread: THREAD,
                    change: ThreadChange::Upsert(vec![entry(1, "new")]),
                },
            },
            None,
        );
        desktop.apply_history_loaded_direct(
            THREAD,
            request,
            Ok(EntryPage {
                entries: vec![entry(0, "old")],
                before: None,
                after: None,
            }),
            &mut Tx::default(),
        );

        let open = desktop
            .model
            .cache
            .open_thread(THREAD)
            .expect("open thread");
        let window = open.history.as_ref().expect("history window");
        assert_eq!(window.transcript.entry_revision(ENTRY), Some(1));
    }

    #[test]
    fn a_session_change_cancels_an_outstanding_history_page() {
        let mut desktop = Desktop::detached();
        desktop.model.connection.live.id = SessionId(1);
        desktop.model.selection.target = ActiveTarget::Thread(THREAD);
        desktop.model.selection.watch = WatchState::Live {
            request: viz_client::WatchId::default(),
            thread: THREAD,
        };
        let request = HistoryRequest {
            anchor: EntryAnchor::Around { entry: ENTRY },
            ticket: desktop.model.tickets.next(),
        };
        desktop.begin_history_request(THREAD, request);

        desktop.handle_session_event(
            SessionEvent::Disconnected {
                error: viz_client::Error::Closed("the session ended".into()),
                was_connected: true,
            },
            None,
        );

        assert!(desktop.model.history_request().is_none());
    }

    #[test]
    fn a_page_keeps_a_revision_for_an_entry_it_had_not_referenced() {
        let mut desktop = Desktop::detached();
        desktop.model.connection.live.id = SessionId(1);
        desktop.model.selection.target = ActiveTarget::Thread(THREAD);
        desktop.model.selection.watch = WatchState::Live {
            request: viz_client::WatchId::default(),
            thread: THREAD,
        };
        desktop.handle_session_event(
            SessionEvent::Change {
                session: SessionId(1),
                change: Change::Thread {
                    request: viz_client::WatchId::default(),
                    thread: THREAD,
                    change: ThreadChange::Upsert(vec![entry_with(LATER, 0, "later")]),
                },
            },
            None,
        );
        let request = HistoryRequest {
            anchor: EntryAnchor::Around { entry: ENTRY },
            ticket: desktop.model.tickets.next(),
        };
        desktop.begin_history_request(THREAD, request);
        // This row is outside the installed transcript, so only the pending
        // page request observes its newer revision.
        desktop.handle_session_event(
            SessionEvent::Change {
                session: SessionId(1),
                change: Change::Thread {
                    request: viz_client::WatchId::default(),
                    thread: THREAD,
                    change: ThreadChange::Upsert(vec![entry_with(TOOL, 1, "new tool")]),
                },
            },
            None,
        );
        desktop.apply_history_loaded_direct(
            THREAD,
            request,
            Ok(EntryPage {
                entries: vec![entry(0, "anchor"), entry_with(TOOL, 0, "old tool")],
                before: None,
                after: None,
            }),
            &mut Tx::default(),
        );

        let open = desktop
            .model
            .cache
            .open_thread(THREAD)
            .expect("open thread");
        let window = open.history.as_ref().expect("history window");
        assert_eq!(window.transcript.entry_revision(TOOL), Some(1));
    }
}
