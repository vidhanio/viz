//! Attachment trigger button, paste/drop input adapters, byte formatting, and
//! image thumbnail / draft pill helpers for [`Desktop`].

use std::path::PathBuf;

use rune::{ClipboardContent, El, ImageCache, TextEdit, Tx, image::Image};
use rune_kit::IconButtonVariant;

use crate::{
    app::Desktop,
    effects::AttachmentSource,
    model::{DraftAttachment, DraftPill},
    theme::{Size, Theme},
    ui,
    update::{ComposerMsg, Msg},
};

/// Dispatches a file-picker attachment request.
pub fn choose(s: &mut Desktop, tx: &mut Tx) {
    s.dispatch(
        Msg::Composer(ComposerMsg::StartAttachments(AttachmentSource::Picker)),
        tx,
    );
}

/// Dispatches attachments for paths dropped onto the composer card.
pub fn drop_files(s: &mut Desktop, paths: &[PathBuf], tx: &mut Tx) {
    if !paths.is_empty() {
        s.dispatch(
            Msg::Composer(ComposerMsg::StartAttachments(AttachmentSource::Files(
                paths.to_vec(),
            ))),
            tx,
        );
    }
}

/// Intercepts pasted files or clipboard images and converts them into pure
/// attachment messages.
pub fn paste(s: &mut Desktop, clip: &ClipboardContent, tx: &mut Tx) -> bool {
    let can_attach = s.model.can_attach_here();
    if !clip.files().is_empty() {
        if !can_attach {
            return false;
        }
        s.dispatch(
            Msg::Composer(ComposerMsg::StartAttachments(AttachmentSource::Files(
                clip.files().to_vec(),
            ))),
            tx,
        );
        return true;
    }
    if let Some(image) = clip.image() {
        if !can_attach {
            return false;
        }
        s.dispatch(
            Msg::Composer(ComposerMsg::StartAttachments(
                AttachmentSource::ClipboardPng(image.png().to_vec()),
            )),
            tx,
        );
        return true;
    }
    false
}

/// Paperclip attach button inside the composer toolbar (`28×28` `icon-sm`).
pub fn button(s: &Desktop, t: &Theme) -> El {
    let title = if s
        .model
        .thread_state()
        .is_some_and(|state| state.attachments.images)
    {
        "Attach files or paste an image"
    } else {
        "Attach files"
    };
    let can_attach = s.model.can_attach_here();
    rune_kit::IconButton::new(&ui::PAPERCLIP)
        .help(title)
        .variant(IconButtonVariant::GhostMuted)
        .control_size(Size::Compact.kit())
        .disabled(!can_attach)
        .on_press_tx(choose)
        .build(&t.k)
        .key("attach")
}

/// Formats byte sizes compactly (`512 B`, `14 KB`, `1.4 MB`, `2.1 GB`) without
/// overflowing on large counts.
#[must_use]
pub fn compact_bytes(bytes: u64) -> String {
    const KIB: u128 = 1024;
    const MIB: u128 = KIB * KIB;
    const GIB: u128 = MIB * KIB;
    let n = u128::from(bytes);
    if n < KIB {
        format!("{n} B")
    } else if n < MIB {
        format!("{} KB", (n + KIB / 2) / KIB)
    } else if n < GIB {
        let tenths = (n * 10 + MIB / 2) / MIB;
        format!("{}.{} MB", tenths / 10, tenths % 10)
    } else {
        let tenths = (n * 10 + GIB / 2) / GIB;
        format!("{}.{} GB", tenths / 10, tenths % 10)
    }
}

/// Image handles follow the active draft. Rune deduplicates and releases
/// decoded content as the handles are acquired and dropped.
#[derive(Default)]
pub struct DraftImages {
    ids: Vec<viz_client::core::RefId>,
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
        self.ids.extend(attachments.iter().map(|a| a.id));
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
    if !attachment.mime.starts_with("image/") || attachment.bytes.is_empty() {
        return None;
    }
    let decoder = decoder.as_mut()?;
    Some(decoder.load_mime(attachment.bytes.to_vec(), &attachment.mime, 256.0, 2.0))
}

/// Drops a failed thumbnail and asks the decoder to try again.
pub fn retry_draft_image(s: &mut Desktop, index: usize) {
    if let Some(attachment) = s.model.composer.draft.attachments.get(index)
        && let Some(handle) = s.widgets.attachment_images.handles.get_mut(index)
    {
        *handle = None;
        *handle = decode(attachment, &mut s.widgets.images);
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
