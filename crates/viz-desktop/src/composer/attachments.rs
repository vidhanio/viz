//! Composer attachment strip (Row A `64×64` media thumbnails with hover remove
//! badge, progress/retry states, and `ImageZoom` lightbox; Row B `28px`
//! non-media file rows).

use rune::{El, SurfaceFit, col, el, icon, row, text};
use rune_kit::IconButtonVariant;

use crate::{
    app::Desktop,
    attachments::compact_bytes,
    motion,
    state::DraftAttachment,
    theme::{
        HAIRLINE, ICON, ICON_MD, ICON_SMALL, RADIUS_CONTROL, RADIUS_PILL, RADIUS_SM, S4, S6, S8,
        S12, S16, S28, Size, Theme,
    },
    ui,
};

/// Side length of a Row A media attachment thumbnail tile (`64×64pt`).
const MEDIA_TILE: f32 = 64.0;
/// Diameter of the top-right circular remove badge on a media thumbnail.
const MEDIA_CLOSE: f32 = 18.0;

/// Renders the two-row attachment strip inside the top of the composer card
/// when at least one attachment is present.
pub fn strip(desktop: &Desktop, theme: &Theme) -> Option<El> {
    let draft = &desktop.model.composer.draft;
    if draft.attachments.is_empty() {
        return None;
    }
    let mut media = Vec::new();
    let mut files = Vec::new();
    for (index, attachment) in draft.attachments.iter().enumerate() {
        if attachment.mime.starts_with("image/") {
            media.push((index, attachment));
        } else {
            files.push((index, attachment));
        }
    }
    let mut stack = col()
        .key("draft-attachments")
        .w_full()
        .px(S16)
        .pt(S12)
        .gap(S8);
    if !media.is_empty() {
        stack = stack.child(
            row()
                .key("draft-media-row")
                .w_full()
                .gap(S8)
                .flex_wrap()
                .children(
                    media
                        .into_iter()
                        .map(|(index, file)| media_tile(desktop, index, file, theme)),
                ),
        );
    }
    if !files.is_empty() {
        stack = stack.child(
            col().key("draft-files-row").w_full().gap(S4).children(
                files
                    .into_iter()
                    .map(|(index, file)| file_row(index, file, theme)),
            ),
        );
    }
    Some(stack)
}

fn media_tile(desktop: &Desktop, index: usize, attachment: &DraftAttachment, theme: &Theme) -> El {
    let decode_error = image_decode_error(desktop, index);
    let border = if decode_error.is_some() {
        theme.danger
    } else {
        theme.hairline
    };
    let preview = desktop
        .attachment_image(index)
        .filter(|img| img.is_ready() && img.error().is_none())
        .map_or_else(
            || {
                row()
                    .size(MEDIA_TILE, MEDIA_TILE)
                    .center()
                    .fill(theme.surface_recessed)
                    .a11y_hidden()
                    .child(icon(&ui::EYE, ICON).color(theme.muted))
            },
            |image| {
                el().size(MEDIA_TILE, MEDIA_TILE)
                    .pixels_fit(image.pixels(), SurfaceFit::Fill)
                    .a11y_hidden()
            },
        );
    let tile = el()
        .key(format!("attachment-media-{}", attachment.id))
        .role("button")
        .label(format!("Preview {}", attachment.name))
        .help(&attachment.name)
        .size(MEDIA_TILE, MEDIA_TILE)
        .radius(RADIUS_CONTROL)
        .clip_rounded(RADIUS_CONTROL)
        .fill(theme.surface_recessed)
        .border(HAIRLINE, border)
        .hover_group()
        .focusable(true)
        .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
        .transition(motion::chip_enter())
        .on_press_tx(move |desktop: &mut Desktop, tx| {
            desktop.widgets.image_zoom.reset();
            desktop.composer_open_lightbox(Some(index), Some(tx));
        })
        .child(preview);

    let close = row()
        .key("media-close")
        .role("button")
        .label(format!("Remove {}", attachment.name))
        .help("Remove")
        .pin(None, Some(S4), Some(S4), None)
        .size(MEDIA_CLOSE, MEDIA_CLOSE)
        .center()
        .radius(RADIUS_PILL)
        .fill(theme.surface_raised)
        .border(HAIRLINE, theme.border_control)
        .focusable(true)
        .focus_ring(HAIRLINE, -HAIRLINE, theme.accent)
        .group_opacity(0.0, 1.0)
        .on_press_tx(move |desktop: &mut Desktop, tx| {
            desktop.composer_remove_attachment(index, tx);
        })
        .child(
            icon(&ui::CLOSE, 11.0)
                .color(theme.text_strong)
                .a11y_hidden(),
        );

    let insert =
        insert_reference(index, &attachment.name, theme).pin(Some(S4), None, None, Some(S4));
    let mut tile = tile.child(insert).child(close);
    if let Some(message) = decode_error {
        tile = tile.child(retry_thumbnail(index, &message, theme));
    }
    tile
}

fn insert_reference(index: usize, name: &str, theme: &Theme) -> El {
    rune_kit::IconButton::new(&ui::LINK)
        .help(format!("Insert {name} at cursor"))
        .variant(IconButtonVariant::GhostMuted)
        .control_size(Size::Micro.kit())
        .on_press_tx(move |desktop: &mut Desktop, tx| {
            desktop.composer_insert_attachment_ref(index, tx);
        })
        .build(&theme.kit)
        .key("insert-reference")
}

fn file_row(index: usize, attachment: &DraftAttachment, theme: &Theme) -> El {
    let bytes = attachment.bytes.len();
    let size_label = (bytes > 0).then(|| compact_bytes(bytes as u64));
    let glyph = ui::file_icon(&attachment.name);

    let mut item = row()
        .key(format!("attachment-file-{}", attachment.id))
        .w_full()
        .h(S28)
        .px(S8)
        .gap(S8)
        .center_y()
        .radius(RADIUS_SM)
        .fill(theme.chip_fill)
        .border(HAIRLINE, theme.hairline)
        .transition(motion::chip_enter())
        .child(icon(glyph, ICON_MD).color(theme.muted).a11y_hidden())
        .child(
            text(&attachment.name)
                .font(theme.panel_row)
                .color(theme.text)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .truncate()
                .help_when_truncated(&attachment.name),
        );

    item = item.child(insert_reference(index, &attachment.name, theme));

    if let Some(size_label) = size_label {
        item = item.child(
            text(size_label)
                .font(theme.mono_micro)
                .color(theme.faint)
                .a11y_hidden(),
        );
    }

    item.child(
        rune_kit::IconButton::new(&ui::CLOSE)
            .help("Remove attachment")
            .variant(IconButtonVariant::GhostMuted)
            .control_size(Size::Micro.kit())
            .on_press_tx(move |desktop: &mut Desktop, tx| {
                desktop.composer_remove_attachment(index, tx);
            })
            .build(&theme.kit)
            .key("remove"),
    )
}

/// Mounts the full-size `rune_kit::Preview` lightbox overlay when an image
/// attachment thumbnail is open.
pub fn lightbox(
    desktop: &Desktop,
    window: [f32; 2],
    reduced: bool,
    theme: &Theme,
    layer: &mut Vec<El>,
) {
    let Some(index) = desktop.model.composer.lightbox else {
        return;
    };
    let Some(attachment) = desktop.model.composer.draft.attachments.get(index) else {
        return;
    };
    let (natural, picture) = desktop
        .attachment_image(index)
        .filter(|img| img.is_ready() && img.error().is_none())
        .map_or_else(
            || {
                (
                    [320.0, 240.0],
                    ui::overlay_surface(
                        col()
                            .key(format!("lightbox-fallback-{index}"))
                            .center()
                            .gap(S6),
                        0.0,
                        theme,
                    )
                    .child(icon(&ui::EYE, ICON_SMALL + S8).color(theme.muted))
                    .child(text(&attachment.name).font(theme.ui).color(theme.text)),
                )
            },
            |image| {
                (
                    image_dims(image.size()),
                    el().key(format!("lightbox-img-{index}"))
                        .pixels(image.pixels()),
                )
            },
        );
    ui::image_lightbox(
        "lightbox-scrim",
        window,
        natural,
        picture,
        &desktop.widgets.image_zoom,
        |desktop: &mut Desktop| &mut desktop.widgets.image_zoom,
        |desktop: &mut Desktop, tx| {
            desktop.composer_open_lightbox(None, Some(tx));
        },
        None,
        reduced,
        theme,
        layer,
    );
}

#[expect(
    clippy::cast_precision_loss,
    reason = "decoded image dimensions are small enough for f32 lightbox sizing"
)]
fn image_dims(size: Option<[u32; 2]>) -> [f32; 2] {
    size.map_or([320.0, 240.0], |[width, height]| {
        [width as f32, height as f32]
    })
}

fn image_decode_error(desktop: &Desktop, index: usize) -> Option<String> {
    let error = desktop.attachment_image(index)?.error()?;
    Some(viz_client::report(&error))
}

/// A retry badge over a thumbnail whose decoder reported an error, pinned at
/// bottom-right so it never overlaps the bottom-left insert button or top-right
/// close badge.
fn retry_thumbnail(index: usize, message: &str, theme: &Theme) -> El {
    rune_kit::IconButton::new(&ui::ROTATE_CW)
        .label("Retry attachment")
        .help(format!("Retry ({message})"))
        .variant(IconButtonVariant::GhostMuted)
        .control_size(Size::Micro.kit())
        .on_press(move |desktop: &mut Desktop| {
            crate::attachments::retry_draft_image(desktop, index);
        })
        .build(&theme.kit)
        .key("retry")
        .pin(None, None, Some(S4), Some(S4))
        .radius(RADIUS_PILL)
        .fill(theme.surface_raised)
        .border(HAIRLINE, theme.danger)
}
