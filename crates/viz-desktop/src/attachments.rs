//! Attachment trigger button, paste/drop input adapters, byte formatting, and
//! image thumbnail / draft pill helpers for [`Desktop`].

use std::path::PathBuf;

use rune::{ClipboardContent, El, ImageCache, TextEdit, Tx, image::Image};
use rune_kit_core::IconButtonVariant;

use crate::{
    app::Desktop,
    platform::AttachmentSource,
    state::{DraftAttachment, DraftPill},
    theme::{Size, Theme},
    ui,
};

/// Opens the OS file picker for attachments.
pub fn choose(desktop: &mut Desktop, tx: &mut Tx) {
    desktop.composer_start_attachments(AttachmentSource::Picker, tx);
}

/// Loads attachments for paths dropped onto the composer card.
pub fn drop_files(desktop: &mut Desktop, paths: &[PathBuf], tx: &mut Tx) {
    if !paths.is_empty() {
        desktop.composer_start_attachments(AttachmentSource::Files(paths.to_vec()), tx);
    }
}

/// Intercepts pasted files or clipboard images and attaches them to the active
/// draft.
pub fn paste(desktop: &mut Desktop, clip: &ClipboardContent, tx: &mut Tx) -> bool {
    let can_attach = desktop.model.can_attach_here();
    if !clip.files().is_empty() {
        if !can_attach {
            return false;
        }
        desktop.composer_start_attachments(AttachmentSource::Files(clip.files().to_vec()), tx);
        return true;
    }
    if let Some(image) = clip.image() {
        if !can_attach {
            return false;
        }
        desktop
            .composer_start_attachments(AttachmentSource::ClipboardPng(image.png().to_vec()), tx);
        return true;
    }
    false
}

/// Paperclip attach button inside the composer toolbar (`28×28` `icon-sm`).
pub fn button(desktop: &Desktop, theme: &Theme) -> El {
    let title = match desktop.model.thread_state().map(|state| state.attachments) {
        Some(caps) if caps.images && caps.audio => "Attach files, audio, or paste an image",
        Some(caps) if caps.images => "Attach files or paste an image",
        Some(caps) if caps.audio => "Attach files or audio",
        _ => "Attach files",
    };
    let can_attach = desktop.model.can_attach_here();
    rune_kit_core::IconButton::new(&ui::PAPERCLIP)
        .help(title)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(Size::Compact.kit())
        .disabled(!can_attach)
        .on_press(choose)
        .build(&theme.kit)
        .key("attach")
}

/// Image handles follow the active draft. Rune deduplicates and releases
/// decoded content as the handles are acquired and dropped.
#[derive(Default)]
pub struct DraftImages {
    ids: Vec<viz_client::draft::RefId>,
    handles: Vec<Option<Image>>,
}

impl DraftImages {
    pub fn sync(&mut self, attachments: &[DraftAttachment], decoder: &mut Option<ImageCache>) {
        if decoder.is_none() {
            return;
        }
        if self.ids.len() == attachments.len()
            && self
                .ids
                .iter()
                .zip(attachments)
                .all(|(id, attachment)| *id == attachment.id)
        {
            return;
        }
        self.ids.clear();
        self.ids
            .extend(attachments.iter().map(|attachment| attachment.id));
        self.handles = attachments
            .iter()
            .map(|attachment| decode(attachment, decoder))
            .collect();
    }

    pub fn get(&self, index: usize) -> Option<&Image> {
        self.handles.get(index)?.as_ref()
    }
}

fn decode(attachment: &DraftAttachment, decoder: &mut Option<ImageCache>) -> Option<Image> {
    if !attachment.mime.starts_with("image/") || attachment.bytes().is_empty() {
        return None;
    }
    let decoder = decoder.as_mut()?;
    Some(decoder.load_mime(attachment.bytes().to_vec(), &attachment.mime, 256.0, 2.0))
}

/// Drops a failed thumbnail and asks the decoder to try again.
pub fn retry_draft_image(desktop: &mut Desktop, index: usize) {
    if let Some(attachment) = desktop.model.composer.draft.attachments.get(index)
        && let Some(handle) = desktop.widgets.attachment_images.handles.get_mut(index)
    {
        *handle = None;
        *handle = decode(attachment, &mut desktop.widgets.images);
    }
}

/// Rebuilds a [`TextEdit`] with `text` and atomic `Mark::Pill` ranges from
/// `pills`.
#[must_use]
pub fn build_draft_edit(text: &str, pills: &[DraftPill]) -> TextEdit {
    let mut edit = TextEdit::new("");
    let mut sorted: Vec<&DraftPill> = pills
        .iter()
        .filter(|pill| {
            pill.range.start < pill.range.end
                && pill.range.end <= text.len()
                && text.is_char_boundary(pill.range.start)
                && text.is_char_boundary(pill.range.end)
        })
        .collect();
    sorted.sort_by_key(|pill| pill.range.start);
    let mut pos = 0usize;
    for pill in sorted {
        if pill.range.start < pos {
            continue;
        }
        if pill.range.start > pos {
            edit.insert(&text[pos..pill.range.start]);
        }
        edit.insert_pill(pill.reference.mark(), &text[pill.range.clone()]);
        pos = pill.range.end;
    }
    if pos < text.len() {
        edit.insert(&text[pos..]);
    }
    edit
}
