//! Direct timeline disclosure, history pagination, entry hydration, file and
//! attachment previews, links, and task cancellation on [`Desktop`].

use std::{mem, ops::Range, path::PathBuf};

use rune::Tx;
use viz_client::{
    Client,
    core::RevisionWindow,
    protocol::{
        CancelChild, ContentVariant, Entry, EntryAnchor, EntryData, EntryId, EntryPage, FileBody,
        FileContent, FileRoot, LineWindow, ListEntries, ReadFile, SendInput, ThreadId, VizUri,
        limits,
    },
};

use super::file_preview::{FilePreview, FilePreviewBody, PreviewFile, PreviewLines};
use crate::{
    app::Desktop,
    state::{
        AsyncSlot, EntryAction, HistoryWindow, MessageTarget, Model, Ticket, TimelineItem,
        Transcript, shell::ThreadWatch, timeline::AttachmentRead,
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
            let open = self.model.cache_mut().open_thread_mut(thread);
            open.history = None;
            open.cancel_history();
            open.revisions.clear_window(RevisionWindow::History);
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
            if self
                .model
                .selection
                .watch
                .requested()
                .is_some_and(|requested| requested.thread == thread)
            {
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
        let Some(watch) = self
            .model
            .selection
            .watch
            .live()
            .filter(|watch| watch.thread == thread)
        else {
            return;
        };
        let ticket = self.model.ticket();
        let generation = watch.generation;
        self.begin_history_request(thread, anchor, ticket);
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
            move |desktop, tx, res| {
                let expected = ThreadWatch { thread, generation };
                if desktop.model.selection.watch.live() != Some(expected)
                    || desktop.model.selection.selected() != Some(thread)
                {
                    return;
                }
                let page = res.ok();
                desktop.apply_history_loaded_direct(thread, anchor, ticket, page, tx);
            },
        );
        if !sent {
            self.finish_history_request(thread);
        }
    }

    /// Records an outstanding history read and retains every revision the
    /// thread watch delivers until that page is installed.
    fn begin_history_request(&mut self, thread: ThreadId, anchor: EntryAnchor, ticket: Ticket) {
        self.model
            .cache_mut()
            .open_thread_mut(thread)
            .begin_history(anchor, ticket);
    }

    /// Drops the outstanding request and its request-scoped revisions.
    fn finish_history_request(&mut self, thread: ThreadId) {
        let Some(open) = self.model.cache_mut().open_thread_existing_mut(thread) else {
            return;
        };
        open.cancel_history();
    }

    /// Replaces the revision index's window references with the entries the
    /// open thread currently shows, retaining the revisions the page used.
    fn sync_revision_windows(&mut self, thread: ThreadId, page: &[Entry]) {
        let Some((transcript, history)) = self.model.cache().open_thread(thread).map(|open| {
            (
                open.transcript.entry_ids().collect::<Vec<_>>(),
                open.history
                    .as_ref()
                    .map(|window| window.transcript.entry_ids().collect::<Vec<_>>())
                    .unwrap_or_default(),
            )
        }) else {
            return;
        };
        let open = self.model.cache_mut().open_thread_mut(thread);
        open.revisions
            .set_window(RevisionWindow::Transcript, transcript);
        open.revisions.set_window(RevisionWindow::History, history);
        open.revisions.observe(page);
    }

    fn apply_history_loaded_direct(
        &mut self,
        thread: ThreadId,
        anchor: EntryAnchor,
        ticket: Ticket,
        page: Option<EntryPage>,
        tx: &mut Tx,
    ) {
        let matches = self
            .model
            .open_thread()
            .and_then(|open| open.pending_history())
            .is_some_and(|pending| pending.matches(anchor, ticket));
        if self.model.selection.selected() != Some(thread) || !matches {
            return;
        }
        let Some(mut page) = page else {
            self.finish_history_request(thread);
            self.show_toast(
                tx,
                "Couldn’t load message history",
                None,
                crate::ui::Tone::Danger,
            );
            return;
        };
        {
            // The page and the live watch travel over different streams, so the
            // page may carry a row older than a revision the watch already
            // applied. Reconcile before any anchor path builds a window from
            // it.
            let open = self.model.cache_mut().open_thread_mut(thread);
            open.reconcile_page(&mut page.entries);
            open.cancel_history();
        }
        match anchor {
            EntryAnchor::Before { entry } => {
                let next_after = {
                    let open = self.model.cache_mut().open_thread_mut(thread);
                    let transcript = open
                        .history
                        .as_mut()
                        .map_or(&mut open.transcript, |window| &mut window.transcript);
                    transcript.prepend(&page);
                    if page.before == Some(entry) {
                        transcript.before = None;
                    }
                    open.history
                        .as_ref()
                        .filter(|window| window.at_bottom == Some(true))
                        .and_then(|window| window.after)
                };
                self.sync_revision_windows(thread, &page.entries);
                if let Some(after_entry) = next_after {
                    self.request_history_direct(thread, EntryAnchor::After { entry: after_entry });
                }
            }
            EntryAnchor::Around { entry } => {
                let transcript = Transcript::from_entries(&page.entries, page.before);
                let target = crate::state::message_row(&transcript, entry);
                if target.is_some() {
                    self.model.cache_mut().open_thread_mut(thread).history = Some(HistoryWindow {
                        transcript,
                        after: page.after,
                        at_bottom: None,
                    });
                }
                self.sync_revision_windows(thread, &page.entries);
                if let Some(target) = target {
                    self.model.timeline.far_from_bottom = false;
                    self.model.timeline.bump_fold_rev();
                    self.end_history_recall();
                    self.reveal_message_direct(thread, target, Some(tx));
                } else {
                    self.show_toast(
                        tx,
                        "Message is no longer available",
                        None,
                        crate::ui::Tone::Warning,
                    );
                }
            }
            EntryAnchor::After { .. } => {
                let reached_tail = {
                    let open = self.model.cache_mut().open_thread_mut(thread);
                    if let Some(window) = &mut open.history {
                        window.transcript.append(&page.entries);
                        window.after = page.after;
                        window.after.is_none()
                    } else {
                        false
                    }
                };
                if reached_tail {
                    self.model.cache_mut().open_thread_mut(thread).history = None;
                }
                self.sync_revision_windows(thread, &page.entries);
                if reached_tail {
                    self.model.timeline.bump_fold_rev();
                    self.end_history_recall();
                    tx.scroll_to_bottom(self.model.timeline_page_key());
                }
            }
            EntryAnchor::Latest => {}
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

    pub fn timeline_load_images(&mut self, ids: Vec<String>) {
        let Some(thread) = self
            .model
            .selection
            .selected()
            .filter(|_| self.model.connected())
        else {
            return;
        };
        for id in ids {
            let ticket = self.model.ticket();
            let slot = self
                .model
                .cache_mut()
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
            if started && self.model.connection.live.request_media(thread, id.clone()) {
                self.spawn_read_attachment(thread, id, AttachmentRead::Inline(ticket));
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
        let request = self.model.ticket();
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
        } else {
            let _ = tx.open_url(url);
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
                    desktop.show_toast(
                        tx,
                        "Couldn’t open file",
                        Some(detail),
                        crate::ui::Tone::Warning,
                    );
                }
            },
        );
        if !spawned {
            self.show_toast(tx, "Offline", None, crate::ui::Tone::Warning);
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
                    desktop.show_toast(
                        tx,
                        "Couldn’t download file",
                        Some(detail),
                        crate::ui::Tone::Warning,
                    );
                }
            },
        );
        if !sent {
            self.show_toast(tx, "Offline", None, crate::ui::Tone::Warning);
        }
    }

    pub fn timeline_file_preview_visible(&mut self, request: Ticket, rows: Range<usize>) {
        if rows.is_empty() || active_preview_file(self, request).is_none() {
            return;
        }
        let next = {
            let Some(preview) = self.widgets.file_preview.as_mut() else {
                return;
            };
            if let FilePreviewBody::Text { lines, .. } = &mut preview.body {
                if lines.pending {
                    lines.visible_while_pending = Some(rows);
                    None
                } else if let Some(start) = lines.next_start(&rows) {
                    lines.pending = true;
                    preview.source.as_ref().map(|file| {
                        (
                            preview.request,
                            file.root.clone(),
                            preview.path.clone(),
                            start,
                        )
                    })
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some((req, root, path, start)) = next {
            self.spawn_read_preview_window(req, root, path, start);
        }
        self.finish_mutation(None, true);
    }

    pub fn timeline_open_file_preview(
        &mut self,
        path: String,
        lines: Option<(usize, usize)>,
        tx: &mut Tx,
    ) {
        let request = self.model.ticket();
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
                let start = lines.map_or(0, |(start, _)| start.saturating_sub(13));
                let root = source.root.clone();
                preview.path.clone_from(&path);
                preview.source = Some(source);
                Some((root, path, start))
            }
            Err(error) => {
                preview.body = FilePreviewBody::Error(error.into());
                None
            }
        };
        self.widgets.file_preview = Some(preview);
        if let Some((root, path, start)) = fetch {
            self.spawn_read_preview_window(request, root, path, start);
        }
        self.finish_mutation(Some(tx), true);
    }

    pub fn timeline_open_attachment_preview(
        &mut self,
        thread: ThreadId,
        id: String,
        name: String,
        tx: &mut Tx,
    ) {
        let request = self.model.ticket();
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
        self.spawn_read_attachment(thread, id, AttachmentRead::Preview(request));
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

    pub fn timeline_tick_tool_clock(&mut self, now: i64, tx: &mut Tx) {
        self.model.disclosure.tool_clock = now;
        self.finish_mutation(Some(tx), true);
    }

    fn open_viz_uri(&mut self, uri: VizUri, tx: &mut Tx) {
        match uri {
            VizUri::Thread {
                thread,
                entry: None,
            } => {
                self.open_delegated_thread(thread, tx);
            }
            VizUri::Thread {
                thread,
                entry: Some(entry),
            } => {
                self.model.git.popup = None;
                if self.model.selection.selected() != Some(thread) {
                    self.select_thread(thread, Some(tx));
                }
                self.model.palette.message_jump = Some((thread, entry));
                self.continue_message_jump(Some(tx));
                self.finish_mutation(Some(tx), false);
            }
            VizUri::Task { task } => {
                if let Some(child) = self
                    .model
                    .delegated()
                    .iter()
                    .find(|child| child.legacy_task_ids.contains(&task))
                    .map(|child| child.id)
                {
                    self.open_delegated_thread(child, tx);
                } else {
                    self.show_toast(
                        tx,
                        "Historical subagent is unavailable",
                        Some(task.short()),
                        crate::ui::Tone::Neutral,
                    );
                }
            }
            VizUri::Entry { entry } => {
                if let Some(thread) = self.model.selection.selected() {
                    self.model.palette.message_jump = Some((thread, entry));
                    self.continue_message_jump(Some(tx));
                    self.finish_mutation(Some(tx), true);
                } else {
                    self.show_toast(
                        tx,
                        "Open a thread to jump to this entry",
                        Some(entry.short()),
                        crate::ui::Tone::Neutral,
                    );
                }
            }
            VizUri::Project { project } => self.open_viz_project_uri(project, tx),
            VizUri::File { path, lines } => {
                self.timeline_open_file_preview(
                    path,
                    lines.map(|(start, end)| (start.get() as usize, end.get() as usize)),
                    tx,
                );
            }
            VizUri::Attachment { thread, id } => {
                let (name, _mime) = lookup_attachment_meta(&self.model, thread, &id);
                self.timeline_open_attachment_preview(thread, id, name, tx);
            }
            VizUri::Model {
                harness,
                model: model_value,
                thinking,
            } => {
                let detail = match (harness, thinking) {
                    (Some(h), Some(level)) => format!("{h} · {model_value} · {level}"),
                    (Some(h), None) => format!("{h} · {model_value}"),
                    (None, Some(level)) => format!("{model_value} · {level}"),
                    (None, None) => model_value,
                };
                self.show_toast(tx, "Model reference", Some(detail), Tone::Neutral);
            }
            VizUri::Run { run } => {
                self.show_toast(tx, "Run reference", Some(run.short()), Tone::Neutral);
            }
            VizUri::Request { request } => {
                let detail = Some(request.short());
                self.show_toast(tx, "Request reference", detail, Tone::Neutral);
            }
            VizUri::Skill { name } => self.show_toast(tx, "Skill", Some(name), Tone::Neutral),
        }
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
                    crate::ui::Tone::Neutral,
                );
            }
            None => self.select_thread(thread, Some(tx)),
        }
    }

    fn open_viz_project_uri(&mut self, project: viz_client::protocol::ProjectId, tx: &mut Tx) {
        let found = self
            .model
            .cache()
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
                crate::ui::Tone::Warning,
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
        let ticket = self.model.ticket();
        if self
            .model
            .connection
            .live
            .request_entry(thread, key.clone(), entry, ticket)
        {
            self.spawn_read_entry(ticket, thread, key, entry);
        }
    }

    fn spawn_read_entry(&mut self, ticket: Ticket, thread: ThreadId, key: String, entry: EntryId) {
        let sent = self.spawn_rpc(
            move |live| async move { fetch_entry(&live.client, thread, entry).await },
            move |desktop, tx, result| {
                if desktop
                    .model
                    .connection
                    .live
                    .pending_entries
                    .get(&(thread, entry))
                    == Some(&ticket)
                {
                    desktop.apply_entry_loaded_direct(thread, &key, entry, result, tx);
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
        thread: ThreadId,
        key: &str,
        entry: EntryId,
        result: Result<(u64, Box<EntryData>), String>,
        tx: &mut Tx,
    ) {
        let next =
            self.model
                .connection
                .live
                .finish_entry(thread, entry, self.model.selection.selected());
        let action = self.model.timeline.entry_actions.remove(&(thread, entry));
        let oversized = self.model.selection.selected() == Some(thread)
            && self
                .model
                .transcript()
                .into_iter()
                .flat_map(|transcript| &transcript.items)
                .any(|item| {
                    item.partial_entry().is_some_and(|(id, size)| {
                        id == entry && size > limits::AUTO_HYDRATE_ENTRY_BYTES
                    })
                });
        match result {
            Ok((rev, loaded)) => {
                if let Some(EntryAction::Preview(request)) = action {
                    if let Some(preview) = self
                        .widgets
                        .file_preview
                        .as_mut()
                        .filter(|p| p.request == request)
                    {
                        preview.body = entry_preview_text(&loaded).map_or_else(
                            || {
                                FilePreviewBody::Error(
                                    "The entry has no displayable output.".into(),
                                )
                            },
                            FilePreviewBody::entry_text,
                        );
                    }
                } else {
                    if let EntryData::Prompt { prompt, .. } = loaded.as_ref()
                        && matches!(action, Some(EntryAction::CopyPrompt))
                    {
                        self.model.timeline.copied_key = Some(format!("copy-{key}"));
                        tx.copy(prompt.display_text());
                    }
                    if !oversized
                        && let Some(open) = self.model.cache_mut().open_thread_existing_mut(thread)
                    {
                        if let Some(window) = &mut open.history {
                            window
                                .transcript
                                .apply_hydration(entry, rev, (*loaded).clone());
                        }
                        open.transcript.apply_hydration(entry, rev, *loaded);
                    }
                }
            }
            Err(error) => {
                if let Some(EntryAction::Preview(request)) = action
                    && let Some(preview) = self
                        .widgets
                        .file_preview
                        .as_mut()
                        .filter(|p| p.request == request)
                {
                    preview.body = FilePreviewBody::Error(error);
                } else {
                    self.show_toast(
                        tx,
                        "Couldn’t load full entry",
                        Some(error),
                        crate::ui::Tone::Danger,
                    );
                }
            }
        }
        if let Some((next_thread, next_key, next_entry, ticket)) = next
            && self.model.connected()
        {
            self.spawn_read_entry(ticket, next_thread, next_key, next_entry);
        }
    }

    fn spawn_read_preview_window(
        &mut self,
        request: Ticket,
        root: Option<FileRoot>,
        path: String,
        start: usize,
    ) {
        let window = LineWindow {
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
                        window: Some(window),
                    })
                    .await
                    .map_err(|error| viz_client::report(&error))?;
                if matches!(file.body, FileBody::Image) {
                    let payload = viz_client::content::file(
                        &live.client,
                        root,
                        &file.path,
                        ContentVariant::Preview { max_px: 1600 },
                        limits::PREVIEW_IMAGE_BYTES,
                    )
                    .await
                    .map_err(|error| viz_client::report(&error))?;
                    Ok((file, Some(payload.bytes)))
                } else {
                    Ok((file, None))
                }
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
        result: Result<(FileContent, Option<Vec<u8>>), String>,
        tx: &mut Tx,
    ) {
        let Some(preview) = self.widgets.file_preview.as_mut() else {
            return;
        };
        if preview.request != request {
            return;
        }
        match result {
            Ok((content, image_bytes)) => {
                preview.path.clone_from(&content.path);
                match content.body {
                    FileBody::Text {
                        text,
                        start_line,
                        line_count,
                        total_lines,
                        ..
                    } => {
                        let start = start_line.saturating_sub(1) as usize;
                        let (known_count, visible) = match &mut preview.body {
                            FilePreviewBody::Text { lines, .. } => {
                                (lines.count, lines.visible_while_pending.take())
                            }
                            _ => (0, None),
                        };
                        let count = total_lines.map_or_else(
                            || known_count.max(start + line_count as usize + 64),
                            |total| total as usize,
                        );
                        if line_count == 0 && count > 0 && start >= count {
                            if let Some(file) = preview.source.as_ref() {
                                let root = file.root.clone();
                                let path = preview.path.clone();
                                self.spawn_read_preview_window(
                                    request,
                                    root,
                                    path,
                                    count.saturating_sub(32),
                                );
                            }
                            return;
                        }
                        let initial = matches!(preview.body, FilePreviewBody::Loading);
                        preview.body = FilePreviewBody::Text {
                            lines: PreviewLines::new(&preview.path, &text, start, count),
                            size: content.size,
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
                    FileBody::Image => {
                        if let Some(bytes) = image_bytes {
                            preview.body = FilePreviewBody::Image { size: content.size };
                            self.decode_preview_image(&content.mime, bytes);
                        } else {
                            preview.body =
                                FilePreviewBody::Error("Couldn’t download preview image".into());
                        }
                    }
                    FileBody::Binary { .. } => {
                        preview.body = FilePreviewBody::Binary {
                            mime: content.mime,
                            size: content.size,
                        };
                    }
                }
            }
            Err(error) => {
                preview.body = FilePreviewBody::Error(error);
            }
        }
    }

    fn spawn_read_attachment(
        &mut self,
        thread: ThreadId,
        id: String,
        preview_request: AttachmentRead,
    ) {
        let id_req = id.clone();
        let id_failed = id.clone();
        let sent = self.spawn_rpc(
            move |live| async move {
                let variant = if matches!(preview_request, AttachmentRead::Preview(_)) {
                    ContentVariant::Original
                } else {
                    ContentVariant::Preview {
                        max_px: limits::ATTACHMENT_PREVIEW_PX,
                    }
                };
                viz_client::content::attachment(
                    &live.client,
                    thread,
                    &id_req,
                    variant,
                    limits::ATTACHMENT_TOTAL_BYTES,
                )
                .await
                .map(|payload| (payload.mime, payload.bytes))
                .map_err(|error| viz_client::report(&error))
            },
            move |desktop, _tx, result| {
                desktop.apply_thread_attachment_loaded_direct(thread, id, preview_request, result);
            },
        );
        if !sent {
            self.apply_thread_attachment_loaded_direct(
                thread,
                id_failed,
                preview_request,
                Err("Server disconnected".into()),
            );
        }
    }

    fn apply_thread_attachment_loaded_direct(
        &mut self,
        thread: ThreadId,
        id: String,
        preview_request: AttachmentRead,
        result: Result<(String, Vec<u8>), String>,
    ) {
        if let AttachmentRead::Preview(req) = preview_request {
            let Some(preview) = self.widgets.file_preview.as_mut() else {
                return;
            };
            if preview.request != req {
                return;
            }
            match result {
                Ok((mime, bytes)) => {
                    let size = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                    if mime.starts_with("image/") {
                        preview.body = FilePreviewBody::Image { size };
                        self.decode_preview_image(&mime, bytes);
                    } else if let Ok(text) = String::from_utf8(bytes) {
                        preview.body = FilePreviewBody::Text {
                            lines: PreviewLines::new(
                                &preview.path,
                                &text,
                                0,
                                text.split_terminator('\n').count(),
                            ),
                            size,
                        };
                    } else {
                        preview.body = FilePreviewBody::Binary { mime, size };
                    }
                }
                Err(error) => {
                    preview.body = FilePreviewBody::Error(error);
                }
            }
            return;
        }

        let AttachmentRead::Inline(ticket) = preview_request else {
            return;
        };
        if self
            .model
            .open_thread()
            .and_then(|open| open.media_slots.get(&id))
            .and_then(AsyncSlot::ticket)
            != Some(ticket)
        {
            return;
        }
        let env = self.model.active_env_key().to_owned();
        let next =
            self.model
                .connection
                .live
                .finish_media(thread, &id, self.model.selection.selected());
        match result {
            Ok((mime, bytes)) => {
                let decodable = mime.starts_with("image/") && !bytes.is_empty();
                if let Some(open) = self.model.cache_mut().open_thread_existing_mut(thread) {
                    let slot = open.media_slots.entry(id.clone()).or_default();
                    if decodable {
                        slot.set_ready(());
                    } else {
                        slot.set_error("Attachment has no image preview");
                    }
                }
                if decodable {
                    self.decode_thread_attachment_image(&env, thread, id, &mime, bytes);
                }
            }
            Err(error) => {
                if let Some(open) = self.model.cache_mut().open_thread_existing_mut(thread) {
                    open.media_slots.entry(id).or_default().set_error(error);
                }
            }
        }
        if let Some((next_thread, next_id)) = next
            && self.model.connected()
            && let Some(ticket) = self
                .model
                .open_thread()
                .and_then(|open| open.media_slots.get(&next_id))
                .and_then(AsyncSlot::ticket)
        {
            self.spawn_read_attachment(next_thread, next_id, AttachmentRead::Inline(ticket));
        }
    }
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
                return Some(match &plan.content {
                    viz_client::protocol::PlanContent::Markdown { text, .. } => text.clone(),
                    viz_client::protocol::PlanContent::Items { entries } => entries
                        .iter()
                        .map(|entry| entry.content.as_str())
                        .collect::<Vec<_>>()
                        .join("\n"),
                });
            }
            viz_client::protocol::Body::Compaction(notice) => return Some(notice.summary.clone()),
            _ => return None,
        },
        EntryData::ToolUpdate { record, .. } => record,
        _ => return None,
    };
    tool.full_output_text().or_else(|| {
        let mut output = String::new();
        for diff in tool.diffs() {
            use std::fmt::Write as _;
            let _ = writeln!(output, "{}", diff.path);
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

fn active_preview_file(s: &Desktop, request: Ticket) -> Option<&FilePreview> {
    let model = &s.model;
    s.widgets.file_preview.as_ref().filter(|preview| {
        model.connected()
            && preview.request == request
            && preview
                .source
                .as_ref()
                .is_some_and(|file| file.session == model.connection.live.id)
    })
}

fn lookup_attachment_meta(model: &Model, thread: ThreadId, id: &str) -> (String, String) {
    if let Some(open) = model.cache().open_thread(thread) {
        for item in &open.transcript.items {
            if let TimelineItem::User(user) = item
                && let Some(att) = user.prompt.attachments().find(|a| a.id == id)
            {
                return (att.name, att.mime);
            }
        }
    }
    (id.to_owned(), "application/octet-stream".into())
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
) -> Result<(u64, Box<EntryData>), String> {
    let (rev, bytes) = viz_client::content::entry_revisioned(
        content,
        thread,
        entry,
        limits::ATTACHMENT_TOTAL_BYTES,
    )
    .await
    .map_err(|error| viz_client::report(&error))?;
    tokio::task::spawn_blocking(move || {
        serde_json::from_slice::<EntryData>(&bytes)
            .map(|data| (rev, Box::new(data)))
            .map_err(|error| viz_client::report(&error))
    })
    .await
    .map_err(|error| viz_client::report(&error))?
}

#[cfg(test)]
mod tests {
    //! A history page can be read before a tool record is replaced but arrive
    //! after the live watch delivered the replacement. The page must not
    //! overwrite the committed revision with the row it was built from.

    use rune::Tx;
    use viz_client::{
        SessionEvent,
        core::Change,
        protocol::{
            Entry, EntryAnchor, EntryData, EntryId, EntryPage, Prompt, ThreadChange, ThreadId,
        },
    };

    use crate::{
        app::Desktop,
        state::{
            SessionId, Ticket,
            shell::{ActiveTarget, ThreadWatch, WatchPhase},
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
        desktop.model.selection.watch = WatchPhase::Live(ThreadWatch {
            thread: THREAD,
            generation: Ticket::default(),
        });
        let anchor = EntryAnchor::Around { entry: ENTRY };
        let ticket = desktop.model.ticket();
        desktop.begin_history_request(THREAD, anchor, ticket);
        desktop.handle_session_event(
            SessionEvent::Change {
                session: SessionId(1),
                generation: Ticket::default(),
                change: Change::Thread {
                    thread: THREAD,
                    change: ThreadChange::Upsert(vec![entry(1, "new")]),
                },
            },
            None,
        );
        desktop.apply_history_loaded_direct(
            THREAD,
            anchor,
            ticket,
            Some(EntryPage {
                entries: vec![entry(0, "old")],
                before: None,
                after: None,
            }),
            &mut Tx::default(),
        );

        let open = desktop
            .model
            .cache()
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
        desktop.model.selection.watch = WatchPhase::Live(ThreadWatch {
            thread: THREAD,
            generation: Ticket::default(),
        });
        let anchor = EntryAnchor::Around { entry: ENTRY };
        let ticket = desktop.model.ticket();
        desktop.begin_history_request(THREAD, anchor, ticket);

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
        desktop.model.selection.watch = WatchPhase::Live(ThreadWatch {
            thread: THREAD,
            generation: Ticket::default(),
        });
        desktop.handle_session_event(
            SessionEvent::Change {
                session: SessionId(1),
                generation: Ticket::default(),
                change: Change::Thread {
                    thread: THREAD,
                    change: ThreadChange::Upsert(vec![entry_with(LATER, 0, "later")]),
                },
            },
            None,
        );
        let anchor = EntryAnchor::Around { entry: ENTRY };
        let ticket = desktop.model.ticket();
        desktop.begin_history_request(THREAD, anchor, ticket);
        // This row is older than the installed transcript, so the live fold
        // stages it instead of showing it.
        desktop.handle_session_event(
            SessionEvent::Change {
                session: SessionId(1),
                generation: Ticket::default(),
                change: Change::Thread {
                    thread: THREAD,
                    change: ThreadChange::Upsert(vec![entry_with(TOOL, 1, "new tool")]),
                },
            },
            None,
        );
        desktop.apply_history_loaded_direct(
            THREAD,
            anchor,
            ticket,
            Some(EntryPage {
                entries: vec![entry(0, "anchor"), entry_with(TOOL, 0, "old tool")],
                before: None,
                after: None,
            }),
            &mut Tx::default(),
        );

        let open = desktop
            .model
            .cache()
            .open_thread(THREAD)
            .expect("open thread");
        let window = open.history.as_ref().expect("history window");
        assert_eq!(window.transcript.entry_revision(TOOL), Some(1));
    }
}
