//! Viewport-driven attachment demand, bounded concurrent fetch/decode jobs,
//! and single-owner cache recency, retryable failures, and request tokens.

use std::collections::{BTreeSet, VecDeque};

use ratatui::backend::Backend;
use viz_app::{ThreadKey, protocol::methods};

use super::{JobGuard, Runtime, jobs::Done};
use crate::images::{ATTACHMENT_CAPACITY, AttachmentAsset, AttachmentKey};

/// Maximum attachment fetch/decode jobs running at once.
pub(super) const MAX_ATTACHMENT_FETCHES: usize = 3;

impl<B: Backend<Error = std::io::Error> + Send + 'static> Runtime<B> {
    /// Synchronizes attachment cache recency and fetches with one frame's
    /// viewport demand recorded in [`crate::Geometry::visible_attachments`].
    pub(super) fn sync_attachments(&mut self, geometry: &crate::Geometry) {
        let current_thread = self.app.active().cloned();
        if current_thread != self.attachment_active_thread {
            if let Some(thread) = &current_thread {
                self.attachment_failed.retain(|key| !key.belongs_to(thread));
            }
            self.attachment_active_thread = current_thread;
        }
        if !self.images.inline_enabled() {
            return;
        }
        let visible = &geometry.visible_attachments;
        if visible.is_empty() {
            while let Some((key, token)) = self.attachment_queue.pop_front() {
                if self.attachment_pending.get(&key) == Some(&token) {
                    let _removed = self.attachment_pending.remove(&key);
                }
            }
            return;
        }
        let visible_set: BTreeSet<AttachmentKey> = visible.iter().cloned().collect();
        let mut kept = VecDeque::new();
        while let Some((key, token)) = self.attachment_queue.pop_front() {
            if visible_set.contains(&key) && self.attachment_pending.get(&key) == Some(&token) {
                kept.push_back((key, token));
            } else if self.attachment_pending.get(&key) == Some(&token) {
                let _removed = self.attachment_pending.remove(&key);
            }
        }
        self.attachment_queue = kept;
        let mut seen = BTreeSet::new();
        let mut used_slots = 0_usize;
        let mut missing = Vec::new();
        for key in visible {
            if !seen.insert(key.clone()) {
                continue;
            }
            if self.images.touch_attachment(key) {
                let _removed = self.attachment_failed.remove(key);
                used_slots = used_slots.saturating_add(1);
            } else if self.attachment_pending.contains_key(key) {
                used_slots = used_slots.saturating_add(1);
            } else if !self.attachment_failed.contains(key) {
                missing.push(key.clone());
            }
        }
        for key in missing {
            if used_slots >= ATTACHMENT_CAPACITY {
                break;
            }
            let token = self.attachment_next_token;
            self.attachment_next_token = self.attachment_next_token.saturating_add(1);
            let _previous = self.attachment_pending.insert(key.clone(), token);
            self.attachment_queue.push_back((key, token));
            used_slots = used_slots.saturating_add(1);
        }
        self.pump_attachments();
    }

    #[expect(
        clippy::excessive_nesting,
        reason = "pumping attachment jobs nests queue, spawn future, and decode result handling"
    )]
    pub(super) fn pump_attachments(&mut self) {
        while self.attachment_active < MAX_ATTACHMENT_FETCHES {
            let Some((key, token)) = self.attachment_queue.pop_front() else {
                break;
            };
            if self.attachment_pending.get(&key) != Some(&token) {
                continue;
            }
            self.attachment_active = self.attachment_active.saturating_add(1);
            let fleet = self.fleet.clone();
            let env = key.env.clone();
            let thread_id = key.thread.clone();
            let digest = key.digest.clone();
            let picker = self.images.picker_clone();
            let job_key = key;
            let guard_key = job_key.clone();
            self.spawn_job(Some(JobGuard::Attachment(guard_key, token)), async move {
                let job_digest = digest.clone();
                let result = match fleet
                    .call(&env, methods::AttachmentGet { thread_id, digest })
                    .await
                {
                    Ok(data) => {
                        let payload = data.data_base64;
                        tokio::task::spawn_blocking(move || {
                            crate::images::decode_attachment_data(&payload, picker.as_ref())
                        })
                        .await
                        .unwrap_or_else(|error| Err(format!("decode image task: {error}")))
                    }
                    Err(error) => Err(format!("fetch image {job_digest}: {error}")),
                };
                Done::AttachmentLoaded {
                    key: job_key,
                    token,
                    result,
                }
            });
        }
    }

    pub(super) fn complete_attachment(
        &mut self,
        key: AttachmentKey,
        token: u64,
        result: Result<AttachmentAsset, String>,
    ) {
        self.attachment_active = self.attachment_active.saturating_sub(1);
        if self.attachment_pending.get(&key) == Some(&token) {
            let _removed = self.attachment_pending.remove(&key);
            match result {
                Ok(asset) => {
                    let _removed = self.attachment_failed.remove(&key);
                    self.images.insert_attachment(key, asset);
                }
                Err(_error) => {
                    let _inserted = self.attachment_failed.insert(key);
                }
            }
        }
        self.pump_attachments();
    }

    pub(super) fn cancel_attachment_thread(&mut self, key: &ThreadKey) {
        let mut kept = VecDeque::new();
        while let Some((attachment, token)) = self.attachment_queue.pop_front() {
            if attachment.belongs_to(key) {
                if self.attachment_pending.get(&attachment) == Some(&token) {
                    let _removed = self.attachment_pending.remove(&attachment);
                }
            } else {
                kept.push_back((attachment, token));
            }
        }
        self.attachment_queue = kept;
        self.attachment_pending
            .retain(|attachment, _token| !attachment.belongs_to(key));
        self.attachment_failed
            .retain(|attachment| !attachment.belongs_to(key));
    }

    pub(super) fn clear_attachment_failures(&mut self, key: &ThreadKey) {
        self.attachment_failed
            .retain(|attachment| !attachment.belongs_to(key));
    }
}
