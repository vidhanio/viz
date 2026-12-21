//! Bounded concurrent attachment fetch/decode jobs and single-owner cache
//! integration.

use anyhow::Result;
use ratatui::backend::Backend;
use viz_app::{ThreadKey, protocol::methods};

use super::{Runtime, jobs::Done};
use crate::{
    Msg,
    images::{AttachmentAsset, AttachmentKey},
    msg::AttachmentOutcome,
};

/// Maximum attachment fetch/decode jobs running at once.
pub(super) const MAX_ATTACHMENT_FETCHES: usize = 3;

#[derive(Debug)]
pub(super) struct AttachmentRequest {
    pub(super) key: ThreadKey,
    pub(super) digest: String,
    pub(super) name: String,
}

impl<B: Backend<Error = std::io::Error> + Send + 'static> Runtime<B> {
    pub(super) fn fetch_attachment(
        &mut self,
        key: ThreadKey,
        digest: String,
        name: String,
    ) -> Result<()> {
        if !self.images.inline_enabled() {
            let _quit = self.dispatch(Msg::AttachmentLoaded {
                key,
                digest,
                outcome: AttachmentOutcome::Failed("inline images unavailable".into()),
            })?;
            return Ok(());
        }
        let attachment_key = AttachmentKey::new(&key, digest.clone());
        if let Some(asset) = self.images.attachment(&attachment_key) {
            let _quit = self.dispatch(Msg::AttachmentLoaded {
                key,
                digest,
                outcome: AttachmentOutcome::Ready {
                    width: asset.width(),
                    height: asset.height(),
                },
            })?;
            return Ok(());
        }
        if !self.attachment_pending.insert(attachment_key) {
            return Ok(());
        }
        self.attachment_requests
            .push_back(AttachmentRequest { key, digest, name });
        self.pump_attachments();
        Ok(())
    }

    #[expect(
        clippy::excessive_nesting,
        reason = "pumping attachment jobs nests queue, spawn future, and decode result handling"
    )]
    pub(super) fn pump_attachments(&mut self) {
        while self.attachment_active < MAX_ATTACHMENT_FETCHES {
            let Some(request) = self.attachment_requests.pop_front() else {
                break;
            };
            self.attachment_active = self.attachment_active.saturating_add(1);
            let fleet = self.fleet.clone();
            let env = request.key.env.clone();
            let thread_id = request.key.id.clone();
            let job_digest = request.digest.clone();
            let job_name = request.name.clone();
            let picker = self.images.picker_clone();
            self.jobs.spawn(async move {
                let result = match fleet
                    .call(
                        &env,
                        methods::AttachmentGet {
                            thread_id,
                            digest: job_digest,
                        },
                    )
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
                    Err(error) => Err(format!("fetch image {job_name}: {error}")),
                };
                Done::AttachmentLoaded {
                    key: request.key,
                    digest: request.digest,
                    result,
                }
            });
        }
    }

    pub(super) fn complete_attachment(
        &mut self,
        key: ThreadKey,
        digest: String,
        result: Result<AttachmentAsset, String>,
    ) -> Result<()> {
        self.attachment_active = self.attachment_active.saturating_sub(1);
        let attachment_key = AttachmentKey::new(&key, digest.clone());
        let still_wanted = self.attachment_pending.remove(&attachment_key);
        if !still_wanted {
            self.pump_attachments();
            return Ok(());
        }
        let outcome = match result {
            Ok(asset) => {
                let outcome = AttachmentOutcome::Ready {
                    width: asset.width(),
                    height: asset.height(),
                };
                self.images.insert_attachment(attachment_key, asset);
                outcome
            }
            Err(error) => AttachmentOutcome::Failed(error),
        };
        self.pump_attachments();
        self.dispatch(Msg::AttachmentLoaded {
            key,
            digest,
            outcome,
        })?;
        Ok(())
    }

    pub(super) fn cancel_attachment_thread(&mut self, key: &ThreadKey) {
        self.attachment_requests
            .retain(|request| request.key != *key);
        self.attachment_pending
            .retain(|attachment| !attachment.belongs_to(key));
    }
}
